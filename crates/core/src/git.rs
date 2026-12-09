//! Git plumbing for workspaces.
//!
//! [`branch_status`] reports a worktree's current branch, how far it is
//! ahead/behind its upstream, and whether it has uncommitted changes — the
//! data the TUI surfaces per workspace. It is deliberately panic-free and
//! returns `None` (rather than erroring) when the directory isn't a git repo,
//! so the caller can run it across every workspace without special-casing.
//!
//! The cleanup of merged branches lives in [`crate::cleanup`], on top of the
//! default-branch resolution and the bounded fetch here.
//!
//! [`pr_statuses`] batches each workspace's PR/CI state out of `gh pr list`, and
//! [`issue_branch`] resolves a GitHub issue reference to the branch GitHub links
//! to it (creating and linking one if there is none yet). Both are network calls
//! with the same off-the-UI-thread contract.
//!
//! Every `gh` invocation goes through [`run_gh`], which pins the environment
//! non-interactive and bounds the call; nothing here shells out to `gh` directly.
//! The one network git call, [`fetch_origin_branch`], sets the same rules up
//! for git: follow it for any other.

use std::process::{Command, Stdio};

/// A worktree's git state at a point in time.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchStatus {
    /// Current branch name, or `None` when HEAD is detached.
    pub branch: Option<String>,
    /// Commits ahead of the upstream (0 when no upstream or in sync).
    pub ahead: u32,
    /// Commits behind the upstream (0 when no upstream or in sync).
    pub behind: u32,
    /// Any uncommitted change (staged, unstaged, or untracked).
    pub dirty: bool,
    /// Whether the branch has a configured upstream at all.
    pub has_upstream: bool,
}

/// Read `working_dir`'s git status via `git status --porcelain=v2 --branch`.
///
/// Returns `None` if the directory isn't a git repo or git fails to run. The
/// porcelain v2 format is stable and locale-independent; this parser tolerates
/// missing fields (a degraded field, never a panic). A background poll must
/// never take `index.lock`, so this runs with `--no-optional-locks`.
pub fn branch_status(working_dir: &str) -> Option<BranchStatus> {
    let out = Command::new("git")
        .args(["--no-optional-locks", "-C", working_dir, "status", "--porcelain=v2", "--branch"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut s = BranchStatus::default();
    for line in text.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            // `(detached)` is the only sentinel on branch.head; an unborn branch
            // still reports its real name here (the `(initial)` marker is on
            // branch.oid, which we ignore).
            s.branch = (head != "(detached)").then(|| head.to_string());
        } else if line.starts_with("# branch.upstream ") {
            // The sole source of truth for "has an upstream" — branch.ab can be
            // absent even with an upstream (e.g. the remote ref was pruned).
            s.has_upstream = true;
        } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
            // Format: "+<ahead> -<behind>".
            for tok in ab.split_whitespace() {
                if let Some(a) = tok.strip_prefix('+') {
                    s.ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = tok.strip_prefix('-') {
                    s.behind = b.parse().unwrap_or(0);
                }
            }
        } else if matches!(line.as_bytes().first(), Some(b'1' | b'2' | b'u' | b'?')) {
            // Content lines: 1=changed, 2=renamed/copied, u=unmerged,
            // ?=untracked. (Ignored `!` lines only appear with --ignored.)
            s.dirty = true;
        }
    }
    Some(s)
}

/// Resolve the ref to diff a branch against, and the cleanups' merge target:
/// the repository's default branch.
/// Prefer the remote's advertised default (`origin/HEAD`), then the common
/// remote/local names, returning the first ref that actually exists. `None`
/// when none resolve (e.g. not a git repo).
///
/// Counterpart of the cleanup gate's `is_default_branch` (in [`crate::cleanup`]):
/// this wants precision (the one true diff and merge base), that wants recall
/// (over-block anything plausibly the default). Don't unify them.
pub(crate) fn default_branch_ref(working_dir: &str) -> Option<String> {
    // Fully-qualified refs (`refs/remotes/…`, `refs/heads/…`) so a tag or local
    // branch named e.g. `origin/main` can't shadow the intended ref — gitrevisions
    // ranks `refs/tags/*` above `refs/remotes/*` for a bare name. `^{commit}`
    // dereferences the symbolic `origin/HEAD` and rejects non-commit refs.
    for cand in [
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
        "refs/heads/main",
        "refs/heads/master",
    ] {
        let exists = Command::new("git")
            .args([
                "-C",
                working_dir,
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{cand}^{{commit}}"),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if exists {
            return Some(cand.to_string());
        }
    }
    None
}

/// One file's section of a PR-style diff (see [`diff_files_vs_default_branch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// The new path (the `b/` side; a delete uses its `a/` side — see
    /// [`file_diff_path`]).
    pub path: String,
    /// That file's diff section, verbatim (from its `diff --git` line to the next).
    pub text: String,
}

/// The `git diff <default>...HEAD` for a worktree, split per file — the "PR-style"
/// diff of every change the current branch has committed since it diverged from
/// the default branch (the `A...B` form excludes the working tree, matching what a
/// PR shows).
///
/// `Some(vec![])` means no difference (HEAD is the default branch, or nothing is
/// committed ahead of it). `None` means the directory isn't a git repo or the
/// default branch couldn't be resolved. Panic-free, meant to run off the UI
/// thread like [`branch_status`].
pub fn diff_files_vs_default_branch(working_dir: &str) -> Option<Vec<FileDiff>> {
    let base = default_branch_ref(working_dir)?;
    // `--no-ext-diff` avoids slow user-configured external diff drivers on the UI
    // thread; `--no-color` keeps ANSI codes out of the captured text regardless of
    // the user's `color.diff` config (the overlay does its own colouring).
    let out = Command::new("git")
        .args([
            "-C",
            working_dir,
            "diff",
            "--no-ext-diff",
            "--no-color",
            &format!("{base}...HEAD"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut files = split_file_diffs(&text);
    // Bound the retained/rendered diff so a pathological worktree can't pin an
    // unbounded string in memory (the overlay separately caps rendered lines).
    // Cap on whole sections — never a truncated `diff --git` fragment — by
    // dropping the sections that overflow the budget, keeping the total ~1 MiB.
    const MAX_BYTES: usize = 1 << 20; // 1 MiB
    let mut used = 0usize;
    // Always keep the first section, even if it alone exceeds the budget — a
    // single huge file should still render (line-capped) rather than vanish.
    let keep = files
        .iter()
        .take_while(|f| {
            let first = used == 0;
            used += f.text.len();
            first || used <= MAX_BYTES
        })
        .count();
    if keep < files.len() {
        files.truncate(keep);
        // Note the drop on the last kept section (not a phantom file row) so the
        // overlay surfaces it without inventing an empty-path entry.
        if let Some(last) = files.last_mut() {
            last.text
                .push_str("\n… diff truncated (over 1 MiB) — use a shell tab for the full diff\n");
        }
    }
    Some(files)
}

/// Split a raw multi-file diff into per-file [`FileDiff`] sections on
/// `"diff --git "` boundaries, deriving each section's path with
/// [`file_diff_path`]. Anything before the first header (usually nothing) is
/// dropped.
fn split_file_diffs(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    for raw in text.split_inclusive('\n') {
        if raw.starts_with("diff --git ") {
            // Path is filled in once the whole section is collected (from its
            // `+++ b/` line — see file_diff_path); the header alone can't be
            // split reliably when the path contains a space.
            files.push(FileDiff { path: String::new(), text: raw.to_string() });
        } else if let Some(cur) = files.last_mut() {
            cur.text.push_str(raw);
        }
    }
    for f in &mut files {
        f.path = file_diff_path(&f.text);
    }
    files
}

/// The new-side path of one `diff --git` section. Prefers the unambiguous
/// `+++ b/<path>` line (a single token from `+++ ` to end-of-line, so a path
/// with spaces is fine); for a delete (`+++ /dev/null`) uses the `--- a/<path>`
/// line instead. Falls back to the `diff --git … b/…` split (then the whole
/// header line) only when neither `+++`/`---` line is present — a git-quoted or
/// special-char path stays on that fallback, which is acceptable. Never panics.
fn file_diff_path(section: &str) -> String {
    let mut plus: Option<&str> = None;
    let mut minus: Option<&str> = None;
    for line in section.lines() {
        // Git appends a literal tab to a `+++`/`---` path that contains spaces
        // (its own ambiguity guard); trim it off the token.
        if let Some(rest) = line.strip_prefix("+++ ") {
            plus = Some(rest.trim_end());
        } else if let Some(rest) = line.strip_prefix("--- ") {
            minus = Some(rest.trim_end());
        }
        if line.starts_with("@@") {
            break; // headers are done once the first hunk starts
        }
    }
    // A present `+++` that isn't /dev/null gives the new path; a delete's
    // /dev/null `+++` defers to the `---` (old) path.
    if let Some(p) = plus
        && p != "/dev/null"
    {
        return p.strip_prefix("b/").unwrap_or(p).to_string();
    }
    if let Some(m) = minus
        && m != "/dev/null"
    {
        return m.strip_prefix("a/").unwrap_or(m).to_string();
    }
    // No usable +++/--- (mode-only change, binary with none): fall back to the
    // header's " b/" split, then the whole header line. Never panics.
    let header = section.lines().next().unwrap_or("");
    header
        .split_once(" b/")
        .map(|(_, b)| b.trim_end().to_string())
        .unwrap_or_else(|| header.trim_end().to_string())
}

/// The `gh` binary to invoke (overridable via `KOMMAND0_GH_BIN`, mirroring the
/// `KOMMAND0_CLAUDE_BIN` override used for the embedded pane).
pub(crate) fn gh_bin() -> String {
    std::env::var("KOMMAND0_GH_BIN").unwrap_or_else(|_| "gh".to_string())
}

/// Last non-empty, trimmed line of some command output (gh prints the PR URL as
/// the last stdout line; this also yields a one-line error from stderr).
pub(crate) fn last_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Wall-clock bound for a subprocess that talks to the network (`gh`, `git
/// fetch`). Generous: a slow GraphQL query is fine, this only trips on a true
/// hang.
const NET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Collect a spawned child's output, giving up after [`NET_TIMEOUT`].
///
/// Reading happens on a helper thread so the pipes can't deadlock. A child that
/// outruns the deadline is left to finish there, never killed: a slow fetch
/// still lands its ref for the next attempt, and killing git wouldn't stop a
/// hung one anyway (the ssh or https helper actually stuck outlives it). A
/// network stall on ssh or https ends in the transport ([`SSH_OPTS`],
/// [`http_stall`]); a stuck server on a live connection, a hung gh API call or
/// a credential helper waiting on a prompt is only abandoned. A non-zero exit
/// is still `Ok`: that's the caller's to inspect.
fn wait_bounded(child: std::process::Child) -> std::io::Result<std::process::Output> {
    wait_bounded_in(child, NET_TIMEOUT)
}

/// [`wait_bounded`] with an explicit deadline, so the give-up path is testable
/// without a 20-second test.
fn wait_bounded_in(
    child: std::process::Child,
    deadline: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(deadline) {
        Ok(out) => out,
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out")),
    }
}

/// Appended to the ssh command kommand0's git runs: batch mode, so nothing
/// prompts, and keepalives, so a connection that stops answering gives up on
/// its own (see [`wait_bounded`]). No connect timeout: a slow ProxyCommand or
/// bastion must still get through. ssh takes an option's FIRST value, so the
/// same option earlier in the user's own ssh command wins, while one in
/// `~/.ssh/config` loses to these (the command line comes first): a different
/// keepalive belongs in `core.sshCommand`.
const SSH_OPTS: &str = "-oServerAliveInterval=10 -oServerAliveCountMax=3 -oBatchMode=yes";

/// The https counterpart of [`SSH_OPTS`]' keepalives, for git's environment: a
/// transfer that makes no progress for 5 minutes gives up. Generous, because a
/// server preparing a big pack only sends a keepalive now and then. Each
/// variable only when the user set neither it nor its `http.lowSpeed*` key
/// (for any URL), which the variable would override; git needs both for a
/// limit, so one they set still gets the other.
pub(crate) fn http_stall(repo_dir: &str) -> Vec<(&'static str, &'static str)> {
    let configured = Command::new("git")
        .args(["-C", repo_dir, "config", "--get-regexp", r"^http\..*lowspeed(limit|time)$"])
        .env_remove("GIT_CONFIG")
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase())
        .unwrap_or_default();
    let set = |var: &str, key: &str| {
        std::env::var_os(var).is_some()
            || configured.lines().any(|l| l.split(' ').next().is_some_and(|k| k.ends_with(key)))
    };
    let limit = set("GIT_HTTP_LOW_SPEED_LIMIT", "lowspeedlimit");
    stall_env(limit, set("GIT_HTTP_LOW_SPEED_TIME", "lowspeedtime"))
}

/// [`http_stall`]'s rule, pure: kommand0's value for each variable the user
/// didn't set.
fn stall_env(limit_set: bool, time_set: bool) -> Vec<(&'static str, &'static str)> {
    [(limit_set, ("GIT_HTTP_LOW_SPEED_LIMIT", "1")), (time_set, ("GIT_HTTP_LOW_SPEED_TIME", "300"))]
        .into_iter()
        .filter_map(|(set, var)| (!set).then_some(var))
        .collect()
}

/// The ssh command git would have used for `repo_dir`, with [`SSH_OPTS`]
/// appended. Batch mode, because `GIT_TERMINAL_PROMPT` and a null stdin do NOT
/// stop ssh asking for a key passphrase on /dev/tty, which from the TUI's
/// worker thread would write into the alt-screen and outlive the timeout.
///
/// Appends rather than clobbers, and follows git's OWN precedence:
/// `GIT_SSH_COMMAND`, else `core.sshCommand`, else `GIT_SSH`, else plain ssh.
/// Setting the environment variable overrides `core.sshCommand` (see
/// git-config(1)), and shadows `GIT_SSH`, so
/// reading only the environment would silently swap out a repo-scoped identity
/// (`core.sshCommand = ssh -i ~/.ssh/id_work`, the usual multi-account setup)
/// for the default key — and on the issue path that failure lands AFTER
/// `gh issue develop` has already written the branch to origin, with every
/// retry failing the same way.
///
/// ssh takes the FIRST value of a repeated option, so someone who has already
/// put an explicit `-oBatchMode=no` in their own command keeps it, and their
/// choice to be prompted stands.
pub(crate) fn batch_ssh_command(repo_dir: &str) -> String {
    let env = std::env::var("GIT_SSH_COMMAND").ok();
    // Only read the config when the environment doesn't already decide it.
    let cfg = env
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .is_none()
        .then(|| git_config_value(repo_dir, "core.sshCommand"))
        .flatten();
    let program = std::env::var("GIT_SSH").ok().filter(|p| !p.is_empty());
    // git reads the variant from the environment first (even empty: that's
    // ssh), as for the command.
    let variant = std::env::var("GIT_SSH_VARIANT").ok();
    let variant = variant.or_else(|| git_config_value(repo_dir, "ssh.variant"));
    let (env, cfg) = (env.as_deref(), cfg.as_deref());
    ssh_command_with_batch_mode(env, cfg, program.as_deref(), variant.as_deref())
}

/// The precedence rule itself, pure so it can be tabled: a non-blank
/// `GIT_SSH_COMMAND` wins, else `core.sshCommand`, else `GIT_SSH` (a program,
/// so quoted as one word), else plain ssh. An empty environment variable is
/// treated as absent: git would die on it (`error: cannot run :`), and
/// repairing it beats propagating it. [`SSH_OPTS`] are OpenSSH's, so a plink,
/// putty, tortoiseplink or `simple` variant gets the command as is. The variant
/// is decided as git decides it: `variant` (any other value means ssh), else
/// the program's name.
fn ssh_command_with_batch_mode(
    env: Option<&str>,
    cfg: Option<&str>,
    program: Option<&str>,
    variant: Option<&str>,
) -> String {
    let line = env.filter(|v| !v.trim().is_empty()).or(cfg);
    let (base, program) = match (line, program) {
        (Some(line), _) => (line.to_string(), first_word(line)),
        (None, Some(program)) => (shell_quote(program), program.to_string()),
        (None, None) => ("ssh".to_string(), "ssh".to_string()),
    };
    let name = program.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    let openssh = match variant {
        Some(v) if v != "auto" => !matches!(v, "plink" | "putty" | "tortoiseplink" | "simple"),
        _ => !matches!(name.trim_end_matches(".exe"), "plink" | "tortoiseplink"),
    };
    if openssh { format!("{base} {SSH_OPTS}") } else { base }
}

/// The program a shell command line runs: its first word as sh splits it,
/// quoted and escaped parts joined (`"/opt/My Tools"/plink`, `My\ Tools/plink`).
fn first_word(line: &str) -> String {
    let mut word = String::new();
    let mut chars = line.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => word.extend(chars.by_ref().take_while(|&c| c != '\'')),
            '"' => {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => word.extend(chars.next()),
                        c => word.push(c),
                    }
                }
            }
            '\\' => word.extend(chars.next()),
            c if c.is_whitespace() => break,
            c => word.push(c),
        }
    }
    word
}

/// A single git config value for `repo_dir`, or `None` when unset (or git
/// couldn't be run). Panic-free: this is called off the UI thread. Read as the
/// rest of git reads it: an inherited `GIT_CONFIG` redirects `git config`
/// alone, to one file.
pub(crate) fn git_config_value(repo_dir: &str, key: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["-C", repo_dir, "config", "--get", key])
        .env_remove("GIT_CONFIG")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// Run `gh <args>` in `cwd`, non-interactively (no prompts, no tty read, no
/// pager, no update notifier). Bounded by a wall-clock timeout because `gh` is a
/// network call: a caller off the UI thread guards a latch on this returning, and
/// gh wedged on the network (proxy black-hole, hung TLS) must not pin it forever.
fn run_gh(gh_bin: &str, cwd: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    // Retry on ETXTBSY ("text file busy"): exec'ing a binary that was just
    // written can transiently fail when another thread's concurrent fork+exec
    // still holds a write fd to it. This is a real race under parallel tests
    // (which exec freshly-written `gh` stubs) on Linux, and possible in the wild
    // right after a `gh` upgrade. It's transient — back off briefly and retry,
    // rather than surfacing it as a bogus "gh not found".
    let mut attempt = 0u32;
    loop {
        let spawned = Command::new(gh_bin)
            .args(args)
            .current_dir(cwd)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_PAGER", "cat")
            // Keep the output machine-shaped: GH_FORCE_TTY would add table
            // headers and ANSI colour to the rows callers parse.
            .env("GH_FORCE_TTY", "")
            .env("CLICOLOR_FORCE", "0")
            // GH_REPO retargets gh at another repo entirely, overriding the one
            // it would infer from the remotes, so a stray one in the environment
            // must never decide which repo we read a PR from or create a branch
            // on. (An explicit `--repo` does win over it, but only the issue
            // path passes one.) An empty value reads as unset.
            .env("GH_REPO", "")
            // `gh issue develop` runs its own `git fetch`, which inherits this
            // environment: without it an encrypted ssh key that isn't in the
            // agent blocks on a /dev/tty prompt, pinning a TUI worker thread
            // past the timeout.
            .env("GIT_TERMINAL_PROMPT", "0")
            // Empty, not unset, as in `fetch_origin_branch`: git asks an askpass
            // helper (VS Code terminals set one) before it reads the above.
            .env("GIT_ASKPASS", "")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_SSH_COMMAND", batch_ssh_command(cwd))
            .envs(http_stall(cwd))
            // gh reads git's config through `git config` too.
            .env_remove("GIT_CONFIG")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let child = match spawned {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 8 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10 * attempt as u64));
                continue;
            }
            Err(e) => return Err(e),
            Ok(child) => child,
        };
        return wait_bounded(child);
    }
}

/// A pull request's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

/// Aggregate CI outcome across a PR's `statusCheckRollup` (see [`pr_statuses`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrChecks {
    Passing,
    Failing,
    Pending,
    None,
}

/// A PR's review decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrReview {
    Approved,
    ChangesRequested,
    ReviewRequired,
    None,
}

/// One pull request's status, as surfaced in the tree/detail panes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrStatus {
    pub number: u64,
    pub state: PrState,
    pub checks: PrChecks,
    pub review: PrReview,
    pub url: String,
}

/// One `gh pr list` per repo → a map of `headRefName` → [`PrStatus`]. Panic-free:
/// returns an empty map on any gh failure (not installed, not authenticated, not
/// a gh-recognised repo) or parse error. Shells out to `gh` (a network call), so
/// callers should run it off the UI thread — like [`branch_status`].
///
/// `branches` are the workspace branches the caller wants. One that isn't among
/// the repo's 100 newest PRs (a busy repo's 100 can span only hours) is looked
/// up again among the user's own PRs (`--author @me`), a second call made only
/// when something is missing.
pub fn pr_statuses(repo_dir: &str, branches: &[String]) -> std::collections::HashMap<String, PrStatus> {
    pr_statuses_with(repo_dir, &gh_bin(), branches)
}

/// The URL of the PR for the branch checked out in `worktree_dir`, asked of
/// gh directly (`gh pr view`), so it finds the PR however busy the repo is,
/// whoever opened it, and under the branch's pushed name. `Err` is one line
/// for the user (gh's own reason, e.g. no PR for the branch). Shells out to
/// `gh` (a network call): run it off the UI thread.
pub fn pr_url(worktree_dir: &str) -> Result<String, String> {
    pr_url_with(worktree_dir, &gh_bin())
}

fn pr_url_with(worktree_dir: &str, gh_bin: &str) -> Result<String, String> {
    let out = run_gh(gh_bin, worktree_dir, &["pr", "view", "--json", "url", "--jq", ".url"])
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "gh CLI not found".to_string(),
            std::io::ErrorKind::TimedOut => "gh timed out: check your network".to_string(),
            _ => format!("couldn't run gh: {e}"),
        })?;
    if !out.status.success() {
        return Err(last_line(&out.stderr));
    }
    let url = last_line(&out.stdout);
    if url.is_empty() {
        return Err("gh returned no PR url".to_string());
    }
    Ok(url)
}

/// Classify a single `statusCheckRollup` item as (is_failure, is_pending). A
/// CheckRun carries `conclusion` (null until it completes) + `status`; a
/// StatusContext carries `state`.
fn classify_check(item: &serde_json::Value) -> (bool, bool) {
    let conclusion = item.get("conclusion").and_then(|v| v.as_str());
    let status = item.get("status").and_then(|v| v.as_str());
    let state = item.get("state").and_then(|v| v.as_str());

    let is_failure = matches!(
        conclusion,
        Some("FAILURE" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE")
    ) || matches!(state, Some("FAILURE" | "ERROR"));
    if is_failure {
        return (true, false);
    }

    // Still running: a CheckRun with no conclusion and no terminal state, one not
    // COMPLETED, or a StatusContext explicitly pending/expected.
    let is_pending = (conclusion.is_none() && state.is_none())
        || matches!(status, Some(s) if s != "COMPLETED")
        || matches!(state, Some("PENDING" | "EXPECTED"));
    (false, is_pending)
}

/// Aggregate a PR's `statusCheckRollup` array into a single [`PrChecks`].
/// Precedence: Failing > Pending > Passing > None (empty array).
fn aggregate_checks(rollup: &serde_json::Value) -> PrChecks {
    let Some(items) = rollup.as_array() else {
        return PrChecks::None;
    };
    if items.is_empty() {
        return PrChecks::None;
    }
    let mut any_pending = false;
    for item in items {
        let (is_failure, is_pending) = classify_check(item);
        if is_failure {
            return PrChecks::Failing;
        }
        any_pending |= is_pending;
    }
    if any_pending {
        PrChecks::Pending
    } else {
        PrChecks::Passing
    }
}

/// [`pr_statuses`] with the `gh` binary injected, so tests can pass a stub path
/// instead of mutating the process environment.
fn pr_statuses_with(
    repo_dir: &str,
    gh_bin: &str,
    branches: &[String],
) -> std::collections::HashMap<String, PrStatus> {
    let mut map = std::collections::HashMap::new();
    // A failed first call (gh missing, not authed, not a gh repo) skips the second.
    if add_pr_list(repo_dir, gh_bin, &[], &mut map) && branches.iter().any(|b| !map.contains_key(b)) {
        add_pr_list(repo_dir, gh_bin, &["--author", "@me"], &mut map);
    }
    map
}

/// One `gh pr list` (plus `extra` args) merged into `map`. Returns false when gh
/// fails or prints something unparseable.
fn add_pr_list(
    repo_dir: &str,
    gh_bin: &str,
    extra: &[&str],
    map: &mut std::collections::HashMap<String, PrStatus>,
) -> bool {
    let mut args = vec![
        "pr",
        "list",
        "--state",
        "all",
        "--limit",
        "100",
        "--json",
        "number,headRefName,state,url,reviewDecision,statusCheckRollup",
    ];
    args.extend_from_slice(extra);
    let out = match run_gh(gh_bin, repo_dir, &args) {
        Ok(o) if o.status.success() => o,
        _ => return false,
    };
    let Ok(prs) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) else {
        return false;
    };
    for pr in prs {
        let Some(branch) = pr.get("headRefName").and_then(|v| v.as_str()) else {
            continue;
        };
        let state = match pr.get("state").and_then(|v| v.as_str()) {
            Some("OPEN") => PrState::Open,
            Some("MERGED") => PrState::Merged,
            _ => PrState::Closed,
        };
        let review = match pr.get("reviewDecision").and_then(|v| v.as_str()) {
            Some("APPROVED") => PrReview::Approved,
            Some("CHANGES_REQUESTED") => PrReview::ChangesRequested,
            Some("REVIEW_REQUIRED") => PrReview::ReviewRequired,
            _ => PrReview::None,
        };
        let checks = pr
            .get("statusCheckRollup")
            .map(aggregate_checks)
            .unwrap_or(PrChecks::None);
        let status = PrStatus {
            number: pr.get("number").and_then(|v| v.as_u64()).unwrap_or(0),
            state,
            checks,
            review,
            url: pr.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        };
        // A branch name can carry several PRs over time (a reused branch may
        // have an old merged/closed PR and a newer open one, and
        // `gh pr list` order isn't guaranteed). Keep the most relevant: an OPEN PR
        // wins over non-open, then the higher (newer) number wins.
        map.entry(branch.to_string())
            .and_modify(|existing| {
                if pr_supersedes(&status, existing) {
                    *existing = status.clone();
                }
            })
            .or_insert(status);
    }
    true
}

/// Whether `a` should replace `b` as the PR shown for a shared branch name.
fn pr_supersedes(a: &PrStatus, b: &PrStatus) -> bool {
    let open_rank = |s: PrState| u8::from(s == PrState::Open);
    (open_rank(a.state), a.number) > (open_rank(b.state), b.number)
}

/// A parsed GitHub issue reference.
struct ParsedRef<'a> {
    /// The issue number, digits only.
    number: &'a str,
    /// `(host, "owner/repo")`, lowercased, when the ref was a URL. `None` for
    /// `123` / `#123`. A URL names a repo that may not be THIS one, so the
    /// resolver must gate it against `origin` before acting on it.
    target: Option<(String, String)>,
}

fn is_all_digits(t: &str) -> bool {
    !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())
}

/// Drop an explicit `:<port>` from an SSH authority, where the port is a
/// transport detail rather than part of the GitHub host (GitHub documents
/// `ssh://git@ssh.github.com:443/o/r` for SSH over 443). An HTTP(S) authority
/// keeps its port: see [`parse_url_head`].
fn strip_ssh_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((h, port)) if is_all_digits(port) => h,
        _ => host,
    }
}

/// `(host, "owner/repo")` from the `[scheme://]host/owner/repo` head of a GitHub
/// web URL, lowercased.
///
/// The port is KEPT. `gh --repo host:port/owner/repo` both parses and dials that
/// port (verified against gh 2.101: it posted to `https://127.0.0.1:18443/api/graphql`),
/// so dropping it would silently point a GHES served off a non-default port at 443.
fn parse_url_head(head: &str) -> Option<(String, String)> {
    let head = head.split_once("://").map(|(_, r)| r).unwrap_or(head);
    let mut parts = head.split('/');
    let (host, owner, repo) = (parts.next()?, parts.next()?, parts.next()?);
    // Exactly host/owner/repo, no empty segment, and no userinfo:
    // `github.com@evil.host/...` reads as github.com but dials evil.host, and a
    // `user:token@` URL must never be echoed into an error or handed to a
    // subprocess. The emptiness checks are load-bearing: without them
    // `https:///o/r/issues/1` and `https://github.com//r/issues/1` are accepted.
    if parts.next().is_some()
        || host.contains('@')
        || host.is_empty()
        || owner.is_empty()
        || repo.is_empty()
    {
        return None;
    }
    Some((
        host.to_ascii_lowercase(),
        format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase()),
    ))
}

/// `(host, "owner/repo")` of the repo a `gh issue develop` URL points at: the
/// second field of a `--list` row, or the `…/tree/<branch>` line the create call
/// prints. `None` when there is no `/tree/` URL to read.
/// Positional, not `rsplit("/tree/")`: a branch name may itself contain
/// `/tree/`, and rsplitting on the last one then yields an over-long head that
/// parses as nothing, silently skipping the check. Taking the first four
/// segments and requiring the fourth to be `tree` is also correct for a repo
/// literally named `tree`, which is why rsplit was there in the first place.
fn linked_branch_repo(url: &str) -> Option<(String, String)> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let mut parts = rest.split('/');
    let (host, owner, repo, tree) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if tree != "tree" {
        return None;
    }
    parse_url_head(&format!("{host}/{owner}/{repo}"))
}

fn parse_issue_ref(s: &str) -> Option<ParsedRef<'_>> {
    let bare = s.strip_prefix('#').unwrap_or(s);
    if is_all_digits(bare) {
        return Some(ParsedRef { number: bare, target: None });
    }
    // URL shape: [scheme://]<host>/<owner>/<repo>/issues/<number>[/][?..|#..]
    let s = s.split(['?', '#']).next()?;
    let s = s.strip_suffix('/').unwrap_or(s);
    // rsplit: the LAST `/issues/` is the separator, so an owner or repo
    // literally named `issues` doesn't shadow it.
    let (head, number) = s.rsplit_once("/issues/")?;
    if !is_all_digits(number) {
        return None;
    }
    Some(ParsedRef { number, target: Some(parse_url_head(head)?) })
}

/// Whether `s` is a GitHub issue reference rather than a workspace name: a bare
/// number (`123`), `#123`, or an issue URL (any host, scheme optional, trailing
/// slash / `?query` / `#fragment` tolerated). Callers pass already-trimmed
/// input: the TUI modal trims on submit, and a CLI positional with stray
/// whitespace is a name, not a ref.
pub fn is_issue_ref(s: &str) -> bool {
    parse_issue_ref(s).is_some()
}

/// `(host, "owner/repo")` of `origin`'s URL, lowercased. `None` when there's no
/// origin, or its URL isn't `host` + `owner/repo` (a local-path remote, which is
/// what most tests use). Deliberately never returns or logs the raw URL: it can
/// carry a token.
///
/// `git remote get-url` expands `url.<base>.insteadOf`, so a rewritten remote
/// resolves correctly; a bare ~/.ssh/config `Host` alias cannot be expanded by
/// anything and stays unusable here, as it already is for gh.
fn origin_slug(repo_dir: &str) -> Option<(String, String)> {
    let out = Command::new("git")
        .args(["-C", repo_dir, "remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout);
    let url = url.trim();
    let url = url.strip_suffix('/').unwrap_or(url);
    let url = url.strip_suffix(".git").unwrap_or(url);
    // `https://host/o/r`, `ssh://git@host[:port]/o/r`, and the scp shape
    // `git@host:o/r`.
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (Some(s.to_ascii_lowercase()), r),
        None => (None, url),
    };
    // Drop userinfo, which lives in the authority only: an `@` in the path
    // (`https://evil.example/x@github.com/o/r`) must not move the host.
    let authority_end = rest.find(if scheme.is_some() { '/' } else { ':' }).unwrap_or(rest.len());
    // git and curl end the authority at `?` and `#` too, so
    // `https://evil.example?@github.com/o/r` connects to evil.example.
    if scheme.is_some() && rest[..authority_end].contains(['?', '#']) {
        return None;
    }
    let rest = match rest[..authority_end].rfind('@') {
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    let (host, path) = match &scheme {
        // With a scheme the path separator is always `/`, so a trailing
        // `:<digits>` on the authority is a port. Whether it survives depends on
        // the transport: an HTTP(S) port is the API endpoint gh must dial, while
        // an ssh port is transport-only (GitHub documents
        // `ssh://git@ssh.github.com:443/o/r` for SSH over 443) and would point
        // gh at a port that serves no API.
        Some(s) => {
            let (host, path) = rest.split_once('/')?;
            let host = if s == "http" || s == "https" { host } else { strip_ssh_port(host) };
            (host, path)
        }
        // In the scp shape `host:path` there is no port, so `git@host:2222/o/r`
        // is a PATH and must stay unparseable rather than pin gh to a repo the
        // user didn't name.
        None => rest.split_once([':', '/'])?,
    };
    let mut parts = path.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    // An `@` or `:` left in owner/repo is a mangled URL (an unencoded `/` in
    // a password): GitHub allows neither, and the slug must never carry a token.
    if parts.next().is_some()
        || host.is_empty()
        || owner.is_empty()
        || repo.is_empty()
        || format!("{owner}{repo}").contains(['@', ':'])
    {
        return None;
    }
    Some((
        host.to_ascii_lowercase(),
        format!("{}/{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase()),
    ))
}

/// The name of the first remote that isn't `origin`, if there is one.
fn other_remote(repo_dir: &str) -> Option<String> {
    remotes(repo_dir).into_iter().find(|r| r != "origin")
}

/// The repo's configured remotes (`git remote`); empty when git fails.
fn remotes(repo_dir: &str) -> Vec<String> {
    let Ok(out) = Command::new("git").args(["-C", repo_dir, "remote"]).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether a branch name is safe to interpolate into a refspec or hand to
/// `git worktree add`. Shared by the issue resolver (names come from the remote),
/// [`crate::cleanup_merged_workspace`] (names come from state, possibly
/// adopted) and [`is_origin_fetchable`], which adds the origin-fetch rules on
/// top. Not a full `git check-ref-format`: the point is that everything
/// reaching a refspec, a `-`-leading argv slot or `create_worktree_from_branch`
/// is boring. A `-evil` branch name really does create a junk tracking ref, and
/// `refs/heads/a..b` REINTERPRETS as a range.
pub(crate) fn is_valid_branch_name(branch: &str) -> bool {
    // `HEAD` is the dangerous one: fetching `+refs/heads/HEAD:refs/remotes/origin/HEAD`
    // writes THROUGH the `refs/remotes/origin/HEAD` symref, so local
    // `origin/<default>` silently moves to that branch's commit and every
    // ahead/behind and default-branch diff is skewed until the next full fetch.
    // git itself refuses to create it, so only the API can. `@` git WILL create,
    // but it is rev-parse shorthand for HEAD, so refuse it here too.
    !(branch.is_empty()
        || branch == "HEAD"
        || branch == "@"
        || branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains("//")
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("@{")
        || branch.contains(['~', '^', ':', '?', '*', '[', '\\'])
        || branch.chars().any(|c| c.is_whitespace() || c.is_control()))
}

/// `create_worktree_from_branch` tries `refs/heads/<branch>` FIRST, so a
/// leftover local branch beats the tracking ref we just fetched. Deleting a
/// workspace leaves its local branch behind, so the leftover is routine and is
/// usually the user's own unpushed work: adopting it is RIGHT whenever it
/// already contains origin's tip. Refuse only when it is behind or genuinely
/// diverged, where adopting it would silently drop what origin (and the linked
/// branch) has.
fn refuse_diverged_local(repo_dir: &str, branch: &str) -> Result<(), String> {
    // No leftover branch, nothing to shadow the tracking ref we just fetched.
    // Settled here rather than by `merge-base`'s exit code: 128 means only
    // "couldn't answer" (an absent ref, but equally an unreadable object), so
    // reading it as "no local branch" would let a real one through unchecked.
    if !crate::worktree::verify_ref(repo_dir, &format!("refs/heads/{branch}")) {
        return Ok(());
    }
    // The branch is really there, so only a clean exit 0 clears it: origin's tip
    // is an ancestor of (or equal to) the local branch, and adopting it keeps
    // everything origin has. Everything else refuses, whether that is 1 (behind
    // or diverged), 128, or no code at all (spawn failed, killed by a signal).
    let contains_origin = Command::new("git")
        .args([
            "-C",
            repo_dir,
            "merge-base",
            "--is-ancestor",
            &format!("refs/remotes/origin/{branch}"),
            &format!("refs/heads/{branch}"),
        ])
        // Null both: a `fatal:` for a missing ref would otherwise be written
        // straight onto the TUI's alt screen from the worker thread.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.code() == Some(0))
        .unwrap_or(false);
    if !contains_origin {
        return Err(format!(
            "the local branch {branch} is behind or has diverged from origin/{branch}; \
             merge, rebase or rename it, then try again"
        ));
    }
    Ok(())
}

/// Fetch the linked branch, then refuse the two ways adopting it could pick the
/// wrong commit. Runs after the name gate: the branch reaches a refspec here.
/// A `--single-branch` clone is widened later, by the checkout itself, so a
/// branch that turns out not to exist never touches the remote's config.
/// `gh_proven_host`: the host gh just answered for, one it holds credentials for
/// (see [`fetch_origin_branch`]).
fn prepare_linked_branch(
    repo_dir: &str,
    branch: &str,
    gh_bin: &str,
    gh_proven_host: Option<&str>,
) -> Result<(), String> {
    fetch_origin_branch(repo_dir, branch, gh_bin, gh_proven_host)?;
    // `create_worktree_from_branch` resolves `refs/remotes/<ref>` BEFORE
    // `refs/remotes/origin/<ref>`, so a linked branch named `alice/fix` would
    // adopt remote `alice`'s `fix` instead. Only an existing ref shadows, hence
    // a lookup rather than a rule against `/`: the names GitHub generates are
    // full of slashes once a repo uses prefixes.
    if crate::worktree::verify_ref(repo_dir, &format!("refs/remotes/{branch}")) {
        return Err(format!(
            "the linked branch {branch} is shadowed by the remote-tracking ref \
             refs/remotes/{branch}; check out origin/{branch} explicitly instead"
        ));
    }
    refuse_diverged_local(repo_dir, branch)
}

/// Single-quote `s` as one shell word. Git runs a `!`-prefixed credential helper
/// through `sh`, and kommand0's own state directory can contain a space.
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Refresh `refs/remotes/origin/<branch>` from origin, bounded and
/// non-interactive, without tags. Explicit refspec: a bare `git fetch origin
/// <branch>` leaves the tracking ref to the configured refspec, and a STALE
/// tracking ref passes `verify_ref` and silently yields a worktree behind
/// origin. A name [`is_origin_fetchable`] rejects is refused before git runs.
/// `gh_proven_host`: the host a gh call pinned to origin's repo just
/// succeeded against, one gh holds credentials for whatever [`gh_serves`]
/// would guess (honored only while origin still points there).
pub(crate) fn fetch_origin_branch(
    repo_dir: &str,
    branch: &str,
    gh_bin: &str,
    gh_proven_host: Option<&str>,
) -> Result<(), String> {
    if !is_origin_fetchable(branch) {
        return Err(head_alias_refusal(branch).unwrap_or_else(|| {
            format!("couldn't fetch {branch} from origin: not a fetchable branch name")
        }));
    }
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let mut git = Command::new("git");
    git.args(["-C", repo_dir]);
    // gh authenticates HTTPS through the credential helper it injects, so a
    // private origin + a bare GH_TOKEN fetches only with this. `-c` APPENDS to
    // the helper list, so a user's own helper still runs first. Only for a
    // GitHub origin ([`gh_credential_helper`]).
    let helper = gh_credential_helper(repo_dir, gh_bin, gh_proven_host);
    if let Some(helper) = &helper {
        git.args(["-c", helper]);
    }
    let spawned = git
        // No auto-maintenance, as config so an older git doesn't choke on a
        // flag (`--no-auto-maintenance` is 2.29+): nothing beyond the one ref.
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        // `--no-tags`: an explicit refspec would still auto-follow tags.
        // `--refmap=`: only this refspec updates a ref, not also the configured
        // `remote.origin.fetch` mappings, which may point into `refs/heads/`.
        .args(["fetch", "origin", &refspec, "--no-tags", "--refmap=", "--no-recurse-submodules"])
        // Empty, not unset: git asks an askpass helper (VS Code terminals set
        // one) before it checks GIT_TERMINAL_PROMPT, and that pops a dialog.
        .env("GIT_ASKPASS", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Git Credential Manager pops its own GUI prompt otherwise.
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_SSH_COMMAND", batch_ssh_command(repo_dir))
        .envs(http_stall(repo_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    match spawned.and_then(wait_bounded) {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            // The cause is git's `fatal:`/`error:` line; the last line is often
            // a generic hint ("and the repository exists.").
            let stderr = String::from_utf8_lossy(&o.stderr);
            let cause = stderr
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("fatal:") || l.starts_with("error:"));
            let detail = cause.map(str::to_string).unwrap_or_else(|| last_line(&o.stderr));
            // Say why gh's login didn't help, when it was held back.
            let held_back = helper.is_none()
                && origin_slug(repo_dir).is_some_and(|(host, _)| is_plain_host(&host));
            let hint = if held_back && detail.contains("could not read Username") {
                " (gh's credentials are lent only to a host gh is set up for: `GH_HOST` or \
                 `gh auth login --hostname`)"
            } else {
                ""
            };
            Err(format!("couldn't fetch {branch} from origin: {detail}{hint}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            Err("git fetch timed out: check your network and try again".to_string())
        }
        Err(e) => Err(format!("couldn't fetch {branch} from origin: {e}")),
    }
}

/// Whether `branch` may be fetched into `refs/remotes/origin/`: a valid branch
/// name ([`is_valid_branch_name`]), no component git refuses (a leading `.`, a
/// `.lock` suffix: git would fail the refspec with a raw "invalid refspec"),
/// and not `HEAD` in any case. On a case-insensitive filesystem (APFS)
/// `refs/remotes/origin/head` IS the `origin/HEAD` symref file, so fetching
/// `head` writes through it and moves `origin/<default>`. Refused on every
/// filesystem, so a repo behaves the same wherever it is cloned. Used by
/// [`fetch_origin_branch`], [`origin_branch_name`] and the widening.
/// Cleanup keeps [`is_valid_branch_name`], so a local `head` still deletes.
pub(crate) fn is_origin_fetchable(branch: &str) -> bool {
    is_valid_branch_name(branch)
        && !is_head_alias(branch)
        && !branch.split('/').any(|c| c.starts_with('.') || c.ends_with(".lock"))
}

/// `HEAD` in any letter case: on a case-insensitive filesystem a branch of
/// that name under `refs/remotes/<remote>/` is the remote's HEAD symref.
pub(crate) fn is_head_alias(name: &str) -> bool {
    name.eq_ignore_ascii_case("HEAD")
}

/// The refusal for a `HEAD` alias ([`is_head_alias`]), `None` for any other
/// name: "branch not found" would be wrong, the name is refused by rule.
pub(crate) fn head_alias_refusal(name: &str) -> Option<String> {
    is_head_alias(name).then(|| {
        format!(
            "refusing branch {name}: on a case-insensitive filesystem it is the remote's HEAD \
             (its default-branch pointer)"
        )
    })
}

/// The origin branch a typed ref names: `x` for `x` or `origin/x`. `Err` with
/// the user-facing reason when that can't be fetched from origin
/// ([`is_origin_fetchable`]).
pub fn origin_branch_name(branch: &str) -> Result<&str, String> {
    let name = branch.strip_prefix("origin/").unwrap_or(branch);
    if is_origin_fetchable(name) {
        return Ok(name);
    }
    Err(head_alias_refusal(name).unwrap_or_else(|| format!("branch not found: {branch}")))
}

/// Whether [`ensure_branch_fetched`] would go to the network for `branch`: a
/// repo root where it doesn't resolve locally, a name worth asking origin for,
/// and an origin that is the remote to ask ([`origin_serves`]). Otherwise the
/// create runs without a fetch: a local hit checks out, a miss fails "branch
/// not found" (or a `HEAD`-alias refusal), a non-repo dir its own error.
pub fn needs_fetch(repo_dir: &str, branch: &str) -> bool {
    crate::worktree::is_git_repo(repo_dir)
        && !crate::worktree::branch_ref_exists(repo_dir, branch)
        && origin_branch_name(branch).is_ok()
        && origin_serves(repo_dir, branch)
}

/// Whether origin is the remote to fetch `branch` (as typed) from: an `origin`
/// remote exists, and the first segment of `branch` names no other remote
/// (`upstream/x` is upstream's `x`, not an origin branch named `upstream/x`).
fn origin_serves(repo_dir: &str, branch: &str) -> bool {
    let remotes = remotes(repo_dir);
    let named = |r: &str| remotes.iter().any(|x| x == r);
    let other = branch.split_once('/').is_some_and(|(first, _)| first != "origin" && named(first));
    named("origin") && !other
}

/// Make `branch` (as typed: `x` or `origin/x`) resolvable by
/// `create_worktree_from_branch`. A non-repo dir and, before any ref lookup, a
/// name origin can't fetch are refused; a ref that already resolves locally is
/// left alone, with no network call; with no `origin`, or a `<remote>/x` for
/// another remote, it is "branch not found". Otherwise `x` is fetched from
/// origin into `refs/remotes/origin/x`. Network on a miss: call it off the UI
/// thread.
pub fn ensure_branch_fetched(repo_dir: &str, branch: &str) -> Result<(), String> {
    // A non-repo subdir would otherwise walk up into a parent repo.
    if !crate::worktree::is_git_repo(repo_dir) {
        return Err(format!("{repo_dir} is not a git repository"));
    }
    // Name rules first, so the answer doesn't depend on which refs exist.
    let name = origin_branch_name(branch)?;
    if crate::worktree::branch_ref_exists(repo_dir, branch) {
        return Ok(());
    }
    if !origin_serves(repo_dir, branch) {
        return Err(format!("branch not found: {branch}"));
    }
    fetch_origin_branch(repo_dir, name, &gh_bin(), None)
}

/// The `-c` that lends gh's credential helper to a fetch from origin, scoped to
/// origin's host (https only: no token over plain http), or `None` when gh
/// holds no credentials meant for that host. gh's helper hands
/// `GH_ENTERPRISE_TOKEN` to ANY host but github.com, so an unscoped helper
/// would send a GHES token to, say, a GitLab origin. `gh_proven_host`: a host gh
/// already answered for, which counts only if origin still points there.
fn gh_credential_helper(repo_dir: &str, gh_bin: &str, gh_proven_host: Option<&str>) -> Option<String> {
    let (host, _) = origin_slug(repo_dir)?;
    if !is_plain_host(&host) {
        return None;
    }
    let gh_host = std::env::var("GH_HOST").ok();
    (gh_proven_host == Some(host.as_str()) || gh_serves(&host, gh_host.as_deref(), &gh_hosts())).then(|| {
        format!("credential.https://{host}.helper=!{} auth git-credential", shell_quote(gh_bin))
    })
}

/// Whether `host` is a plain `name[:port]`. It lands in a `-c` KEY, and git
/// splits `-c` at the first `=`: a crafted origin host (`…:443.helper=!sh<x;`)
/// would otherwise inject a helper command.
fn is_plain_host(host: &str) -> bool {
    let (name, port) = host.split_once(':').unwrap_or((host, "0"));
    !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
}

/// Whether gh holds credentials meant for `host` (lowercase, maybe with a
/// `:port`): github.com, a GHE.com tenant, `$GH_HOST`, or a host gh is logged
/// in to (`logged_in`, from its `hosts.yml`).
fn gh_serves(host: &str, gh_host: Option<&str>, logged_in: &[String]) -> bool {
    let bare = host.split(':').next().unwrap_or(host);
    let named = |h: &str| h.eq_ignore_ascii_case(host) || h.eq_ignore_ascii_case(bare);
    bare == "github.com"
        || bare.ends_with(".ghe.com")
        || gh_host.is_some_and(named)
        || logged_in.iter().any(|h| named(h))
}

/// The hosts gh is logged in to: the top-level keys of its `hosts.yml`
/// (`$GH_CONFIG_DIR`, else `$XDG_CONFIG_HOME/gh`, else `~/.config/gh`). Empty
/// when there is none.
fn gh_hosts() -> Vec<String> {
    let env_dir = |var: &str| std::env::var_os(var).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let dir = env_dir("GH_CONFIG_DIR")
        .or_else(|| env_dir("XDG_CONFIG_HOME").map(|d| d.join("gh")))
        .or_else(|| dirs::home_dir().map(|h| h.join(".config/gh")));
    dir.and_then(|d| std::fs::read_to_string(d.join("hosts.yml")).ok())
        .map(|text| parse_gh_hosts(&text))
        .unwrap_or_default()
}

/// The top-level keys of a gh `hosts.yml`: one host per unindented `key:` line.
fn parse_gh_hosts(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.starts_with([' ', '\t', '#']))
        .filter_map(|l| l.trim_end().strip_suffix(':'))
        .map(|h| h.trim_matches(['"', '\'']).to_ascii_lowercase())
        .collect()
}

/// Map a `run_gh` spawn/timeout failure onto its user-facing message. A non-zero
/// exit isn't one of these: the caller reads `status` itself.
///
/// Only `NotFound` earns the "install it" hint. A non-executable binary
/// (EACCES) or an exhausted ETXTBSY retry arrive here too, and telling that
/// user to install the gh they already have sends them down the wrong path. (A
/// deleted working directory is NOT one of these: `current_dir` on a missing
/// path also reports `NotFound`, so it still gets the install hint.)
fn gh_unavailable(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::TimedOut => {
            "gh timed out: check your network and try again".to_string()
        }
        std::io::ErrorKind::NotFound => {
            "gh CLI not found: install GitHub CLI to create a branch from an issue".to_string()
        }
        _ => format!("couldn't run gh: {e}"),
    }
}

/// Refuse a linked branch that lives in a repo other than the pinned one.
///
/// A linked branch is NOT necessarily in this repo: `gh issue develop
/// --branch-repo` creates one elsewhere, and GitHub's Development panel offers a
/// repository picker. `--list` reports only the branch NAME plus a URL, and the
/// name alone is indistinguishable from a branch of ours, so without this we
/// would fetch that name from `origin` and — whenever origin happens to have an
/// unrelated branch by the same name — silently check the user out onto the
/// wrong one, where their PR would never close the issue.
///
/// Only enforced when a pin exists: with no `owner/repo` origin there is nothing
/// to compare against (and the caller has already refused that case whenever a
/// second remote could be chosen). A URL we can't parse is left alone rather
/// than treated as foreign, so a change in gh's output shape degrades to today's
/// behaviour instead of blocking every lookup.
fn refuse_a_foreign_linked_branch(
    pin: &Option<String>,
    url: Option<&str>,
    number: &str,
    branch: &str,
) -> Result<(), String> {
    let Some(pin) = pin else { return Ok(()) };
    let Some((host, slug)) = url.and_then(linked_branch_repo) else {
        return Ok(());
    };
    if format!("{host}/{slug}") != *pin {
        return Err(format!(
            "issue {number}'s linked branch {branch} lives in {host}/{slug}, not {pin}; \
             check that branch out from its own repo instead"
        ));
    }
    Ok(())
}

/// The branch kommand0 asks GitHub for when it creates an issue's linked
/// branch: GitHub's own `<number>-<title>` shape (lowercased, every run of
/// non-alphanumerics one `-`), with the accents stripped. `None` when no word
/// of the title survives, so the caller leaves the name to GitHub.
pub(crate) fn issue_branch_name(number: &str, title: &str) -> Option<String> {
    let folded = crate::worktree::strip_accents(title).to_lowercase();
    let mut slug = String::new();
    for word in folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        // ponytail: 60-byte cap keeps the worktree dir far from a filename
        // limit; raise it if titles come out cut short.
        if slug.len() + 1 + word.len() > 60 {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(word);
    }
    (!slug.is_empty()).then(|| format!("{number}-{slug}"))
}

/// The branch GitHub links to an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueBranch {
    pub branch: String,
    /// The branch already existed and was adopted, rather than created now.
    pub reused: bool,
}

/// Resolve a GitHub issue reference to the branch GitHub links to it, via
/// `gh issue develop`: an existing linked branch is reused, otherwise a new one
/// is created on `origin` and linked (a remote write).
///
/// On `Ok` the branch exists on `origin`, `refs/remotes/origin/<branch>` has
/// just been fetched from it, and no local branch of that name is missing
/// origin's tip, so `create_worktree_from_branch` adopts either the linked
/// branch or a local branch that already contains it.
///
/// Makes network calls; call it off the UI thread.
pub fn issue_branch(repo_dir: &str, issue_ref: &str) -> Result<IssueBranch, String> {
    issue_branch_with(repo_dir, issue_ref, &gh_bin())
}

fn issue_branch_with(repo_dir: &str, issue_ref: &str, gh_bin: &str) -> Result<IssueBranch, String> {
    // ONE origin lookup, used for both the URL gate and the --repo pin.
    let origin = origin_slug(repo_dir);
    let parsed = parse_issue_ref(issue_ref).ok_or_else(|| {
        "not a GitHub issue reference (expected 123, #123, or an issue URL)".to_string()
    })?;
    if let Some((host, slug)) = &parsed.target {
        // A pasted URL can name ANY repo on ANY host. Un-gated, an upstream or
        // third-party URL makes `gh issue develop` create the linked branch on
        // THAT repo (silently, not this workspace's), and an attacker-chosen
        // host gets dialled with whatever GH_* credentials run_gh inherits.
        // Compare against origin: local, no network, no hardcoded github.com,
        // so GHES still works.
        let Some((o_host, o_slug)) = &origin else {
            return Err(format!(
                "can't check the issue URL ({host}/{slug}) against origin: origin isn't an \
                 owner/repo URL. Pass the issue number instead"
            ));
        };
        if (o_host, o_slug) != (host, slug) {
            return Err(format!(
                "that issue URL points at {host}/{slug}, but this repo's origin is {o_host}/{o_slug}"
            ));
        }
    }
    // Past the gate the URL and the number denote the same issue by
    // construction, so gh is handed digits only: no URL shapes to probe, no
    // credential echo, no arbitrary host reach.
    let number = parsed.number;

    // Pin every gh call to origin. Unpinned, gh scores ALL remotes and
    // `upstream` wins over `origin`, so in a fork checkout an issue ref would
    // create and link a branch on UPSTREAM, and the worktree add would then die
    // with "branch not found" after an irreversible remote write. Derived from
    // `origin` ONLY, never from the pasted URL; the host prefix keeps GHES
    // working. A local-path origin (or none at all) means no pin, and gh infers
    // as it does today.
    let pin = origin.as_ref().map(|(h, s)| format!("{h}/{s}"));
    // Unpinned, gh only infers safely while `origin` is its sole candidate, so
    // bail before the first call rather than after the remote write. Origin's URL
    // stays out of the message: it can carry a token.
    if pin.is_none()
        && let Some(other) = other_remote(repo_dir)
    {
        return Err(format!(
            "can't tell gh which repo to use: origin isn't an owner/repo URL, and gh may \
             pick the remote {other} instead. Point origin at the repo you mean, or check \
             the linked branch out by name"
        ));
    }

    let mut args: Vec<&str> = vec!["issue", "develop", "--list"];
    if let Some(p) = &pin {
        args.extend(["--repo", p.as_str()]);
    }
    args.extend(["--", number]);
    let out = run_gh(gh_bin, repo_dir, &args).map_err(|e| gh_unavailable(&e))?;
    if !out.status.success() {
        // A PR number, an unauthenticated gh, an issue that isn't on origin:
        // all abort here, so the create call is never reached.
        return Err(format!("couldn't look up issue {number}: {}", last_line(&out.stderr)));
    }
    // Piped `--list` output is bare `branch<TAB>url` rows, no header. Take the
    // first field: refnames can't contain whitespace.
    let text = String::from_utf8_lossy(&out.stdout);
    let rows: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if rows.len() > 1 {
        let names: Vec<&str> = rows.iter().filter_map(|r| r.split_whitespace().next()).collect();
        return Err(format!(
            "issue {number} has {} linked branches ({}): check one out explicitly",
            rows.len(),
            names.join(", ")
        ));
    }
    if let Some(row) = rows.first() {
        let branch = row.split_whitespace().next().unwrap_or("").to_string();
        // `{:?}` escapes control characters.
        if !is_valid_branch_name(&branch) {
            return Err(format!("gh returned an unusable branch name ({branch:?})"));
        }
        refuse_a_foreign_linked_branch(&pin, row.split_whitespace().nth(1), number, &branch)?;
        prepare_linked_branch(repo_dir, &branch, gh_bin, origin.as_ref().map(|(h, _)| h.as_str()))?;
        return Ok(IssueBranch { branch, reused: true });
    }

    // No linked branch yet: ask GitHub to create one. No `--base`, linked
    // branches start from the repo's default branch. The name is ours
    // (`issue_branch_name`), not GitHub's: GitHub keeps the title's accents
    // (`359-frizbi-ajándék…`) and then flags its own ref on every PR. Best
    // effort: a failed title lookup, or a title with no usable word, leaves
    // the naming to GitHub as before rather than dead-ending the issue.
    let mut view: Vec<&str> = vec!["issue", "view", "--json", "title", "--jq", ".title"];
    if let Some(p) = &pin {
        view.extend(["--repo", p.as_str()]);
    }
    view.extend(["--", number]);
    let name = match run_gh(gh_bin, repo_dir, &view) {
        Ok(out) if out.status.success() => {
            issue_branch_name(number, String::from_utf8_lossy(&out.stdout).trim())
        }
        _ => None,
    };
    let mut args: Vec<&str> = vec!["issue", "develop"];
    if let Some(p) = &pin {
        args.extend(["--repo", p.as_str()]);
    }
    if let Some(n) = &name {
        args.extend(["--name", n.as_str()]);
    }
    args.extend(["--", number]);
    let out = run_gh(gh_bin, repo_dir, &args).map_err(|e| gh_unavailable(&e))?;
    if !out.status.success() {
        return Err(format!(
            "couldn't create a branch for issue {number}: {}",
            last_line(&out.stderr)
        ));
    }
    // stdout's last non-empty line is `github.com/<owner>/<repo>/tree/<branch>`
    // (no scheme). rsplit: the LAST `/tree/` is the separator, so an owner or
    // repo named `tree` parses correctly. The raw line goes into the failure
    // message: after a successful create, it is the operator's only record of
    // what gh just made on origin.
    let line = last_line(&out.stdout);
    let branch = line.rsplit_once("/tree/").map(|(_, b)| b.trim().to_string()).unwrap_or_default();
    if !is_valid_branch_name(&branch) {
        return Err(format!(
            "gh returned an unusable branch name ({branch:?}); last output line was {line:?}"
        ));
    }
    // We never pass `--branch-repo`, so this should always be the pinned repo.
    // Only WARN if it isn't: gh has already created the branch on the remote by
    // now, and refusing here would dead-end the issue (the retry takes the
    // `--list` path and refuses again). A repo renamed on GitHub since the
    // remote URL was set is enough to trip it, with nothing wrong.
    if let Err(e) = refuse_a_foreign_linked_branch(&pin, Some(line.as_str()), number, &branch) {
        tracing::warn!("{e}");
    }
    prepare_linked_branch(repo_dir, &branch, gh_bin, origin.as_ref().map(|(h, _)| h.as_str()))?;
    Ok(IssueBranch { branch, reused: false })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::TempDir;

    /// Init a git repo with a deterministic default branch + commit identity, so
    /// commits succeed on a machine with no global git config.
    pub(crate) fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    pub(crate) fn init_repo(dir: &Path) {
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.email", "t@t"]);
        git(dir, &["config", "user.name", "t"]);
        // A developer with global `commit.gpgsign = true` would otherwise have
        // every commit here block on a signing agent.
        git(dir, &["config", "commit.gpgsign", "false"]);
        // A global `false` would leave the cleanup's reflog check nothing to read.
        git(dir, &["config", "core.logAllRefUpdates", "true"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "init"]);
    }

    #[test]
    fn clean_repo_reports_branch_and_no_changes() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let s = branch_status(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(s.branch.as_deref(), Some("main"));
        assert!(!s.dirty);
        assert!(!s.has_upstream);
        assert_eq!((s.ahead, s.behind), (0, 0));
    }

    #[test]
    fn untracked_and_modified_files_are_dirty() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        std::fs::write(tmp.path().join("new.txt"), "x").unwrap();
        let s = branch_status(tmp.path().to_str().unwrap()).unwrap();
        assert!(s.dirty, "untracked file is dirty");

        std::fs::write(tmp.path().join("a.txt"), "changed").unwrap();
        let s = branch_status(tmp.path().to_str().unwrap()).unwrap();
        assert!(s.dirty, "modified tracked file is dirty");
    }

    #[test]
    fn not_a_git_repo_returns_none() {
        let tmp = TempDir::new().unwrap();
        assert!(branch_status(tmp.path().to_str().unwrap()).is_none());
    }

    #[test]
    fn detached_head_has_no_branch() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        // Detach onto the current commit.
        git(tmp.path(), &["checkout", "--detach", "HEAD"]);
        let s = branch_status(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(s.branch, None);
    }

    #[test]
    fn ahead_of_upstream_is_reported() {
        // A bare "remote" + a clone that commits one extra commit.
        let remote = TempDir::new().unwrap();
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        let work = TempDir::new().unwrap();
        let wp = work.path().join("clone");
        git(
            work.path(),
            &["clone", remote.path().to_str().unwrap(), wp.to_str().unwrap()],
        );
        git(&wp, &["config", "user.email", "t@t"]);
        git(&wp, &["config", "commit.gpgsign", "false"]);
        git(&wp, &["config", "user.name", "t"]);
        std::fs::write(wp.join("a.txt"), "1").unwrap();
        git(&wp, &["add", "."]);
        git(&wp, &["commit", "-m", "c1"]);
        git(&wp, &["push", "-u", "origin", "main"]);
        // One more local commit -> ahead by 1.
        std::fs::write(wp.join("b.txt"), "2").unwrap();
        git(&wp, &["add", "."]);
        git(&wp, &["commit", "-m", "c2"]);

        let s = branch_status(wp.to_str().unwrap()).unwrap();
        assert!(s.has_upstream, "tracking branch has an upstream");
        assert_eq!(s.ahead, 1, "one unpushed commit");
        assert_eq!(s.behind, 0);
    }

    #[test]
    fn branch_status_leaves_the_index_alone() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        // Stale stat data on an unchanged file: a status that may take the
        // optional lock refreshes it by rewriting the index.
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(tmp.path().join("a.txt"))
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        let index = tmp.path().join(".git/index");
        let before = std::fs::read(&index).unwrap();

        branch_status(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read(&index).unwrap(), before, "branch_status rewrote the index");

        git(tmp.path(), &["status"]);
        assert_ne!(std::fs::read(&index).unwrap(), before, "a plain status refreshes the index");
    }

    /// Write an executable shell stub at `path` with the given body.
    fn write_stub(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    // --- diff_files_vs_default_branch ---

    #[test]
    fn diff_splits_committed_changes_into_per_file_sections() {
        // Two files in different dirs, changed on a branch → two FileDiffs with
        // the right (b/-side) paths and each file's own +/- content.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path()); // main + a.txt "hello"
        git(tmp.path(), &["switch", "-c", "feature"]);
        std::fs::write(tmp.path().join("a.txt"), "hello world").unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), "fn main() {}\n").unwrap();
        git(tmp.path(), &["add", "."]);
        git(tmp.path(), &["commit", "-m", "edit"]);

        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(files.len(), 2, "one section per changed file: {files:?}");
        let by_path: std::collections::HashMap<&str, &str> =
            files.iter().map(|f| (f.path.as_str(), f.text.as_str())).collect();
        assert!(by_path.contains_key("a.txt"), "parsed the top-level path: {files:?}");
        assert!(by_path.contains_key("src/lib.rs"), "parsed the nested path: {files:?}");
        assert!(by_path["a.txt"].contains("+hello world"), "a.txt shows its added line");
        assert!(by_path["a.txt"].starts_with("diff --git "), "section starts at its header");
        assert!(by_path["src/lib.rs"].contains("+fn main() {}"), "src/lib.rs shows its content");
        // Each section is self-contained (a file's text doesn't leak the other's).
        assert!(!by_path["a.txt"].contains("fn main"), "sections don't bleed into each other");
    }

    #[test]
    fn diff_is_empty_on_the_default_branch() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path()); // HEAD == main
        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        assert!(files.is_empty(), "HEAD is the default branch → no diff: {files:?}");
    }

    #[test]
    fn diff_excludes_uncommitted_changes() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        git(tmp.path(), &["switch", "-c", "feature"]);
        // Working-tree change only — never committed.
        std::fs::write(tmp.path().join("a.txt"), "dirty").unwrap();
        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        assert!(files.is_empty(), "committed-only diff excludes the working tree: {files:?}");
    }

    #[test]
    fn diff_is_none_outside_a_repo() {
        let tmp = TempDir::new().unwrap();
        assert!(diff_files_vs_default_branch(tmp.path().to_str().unwrap()).is_none());
    }

    #[test]
    fn diff_is_pr_style_when_default_branch_advances() {
        // The load-bearing property of the three-dot `A...B` form: after the
        // branch diverges, later commits on the default branch must NOT show as
        // removals (two-dot `A..B` would show them). Pins the merge-base semantics.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path()); // main + a.txt
        git(tmp.path(), &["switch", "-c", "feature"]);
        std::fs::write(tmp.path().join("feat.txt"), "feature").unwrap();
        git(tmp.path(), &["add", "."]);
        git(tmp.path(), &["commit", "-m", "add feat"]);
        // main advances independently after the branch diverged.
        git(tmp.path(), &["switch", "main"]);
        std::fs::write(tmp.path().join("main.txt"), "main").unwrap();
        git(tmp.path(), &["add", "."]);
        git(tmp.path(), &["commit", "-m", "add main"]);
        git(tmp.path(), &["switch", "feature"]);

        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"feat.txt"), "shows the branch's own change: {paths:?}");
        assert!(
            !paths.contains(&"main.txt"),
            "three-dot must not show the default branch's later commits: {paths:?}"
        );
    }

    #[test]
    fn diff_resolves_master_when_main_is_absent() {
        // Exercises the fallback walk past refs/heads/main to refs/heads/master
        // (the base-resolution chain, not just the last-resort local `main`).
        let tmp = TempDir::new().unwrap();
        git(tmp.path(), &["init", "-b", "master"]);
        git(tmp.path(), &["config", "user.email", "t@t"]);
        git(tmp.path(), &["config", "commit.gpgsign", "false"]);
        git(tmp.path(), &["config", "user.name", "t"]);
        std::fs::write(tmp.path().join("a.txt"), "hello").unwrap();
        git(tmp.path(), &["add", "."]);
        git(tmp.path(), &["commit", "-m", "init"]);
        git(tmp.path(), &["switch", "-c", "feature"]);
        std::fs::write(tmp.path().join("a.txt"), "hello world").unwrap();
        git(tmp.path(), &["commit", "-am", "edit"]);

        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "a.txt");
        assert!(files[0].text.contains("+hello world"), "based against master: {files:?}");
    }

    #[test]
    fn diff_path_of_a_rename_into_a_subdir_is_the_new_side() {
        // A committed rename into a subdir: the path must be the new (`b/`) side,
        // taken from `+++ b/...`, not the old location.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path()); // main + a.txt
        git(tmp.path(), &["switch", "-c", "feature"]);
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        std::fs::rename(tmp.path().join("a.txt"), tmp.path().join("sub/moved.txt")).unwrap();
        git(tmp.path(), &["add", "-A"]);
        git(tmp.path(), &["commit", "-m", "rename into sub"]);

        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"sub/moved.txt"), "path is the new b/ side: {paths:?}");
    }

    #[test]
    fn diff_path_of_a_delete_is_the_deleted_file_not_dev_null() {
        // A committed delete: `+++ /dev/null` must fall through to the `--- a/...`
        // (old) path — never "/dev/null".
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path()); // main + a.txt
        git(tmp.path(), &["switch", "-c", "feature"]);
        std::fs::remove_file(tmp.path().join("a.txt")).unwrap();
        git(tmp.path(), &["commit", "-am", "delete a.txt"]);

        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "a.txt", "delete keeps the deleted path: {files:?}");
    }

    #[test]
    fn diff_path_with_a_space_in_a_directory_name() {
        // A dir name with a space makes the `diff --git a/… b/…` header ambiguous
        // (`a b/` matches the wrong `" b/"`); deriving from `+++ b/` gets it right.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        git(tmp.path(), &["switch", "-c", "feature"]);
        std::fs::create_dir(tmp.path().join("a b")).unwrap();
        std::fs::write(tmp.path().join("a b/c.txt"), "x\n").unwrap();
        git(tmp.path(), &["add", "-A"]);
        git(tmp.path(), &["commit", "-m", "add spaced dir"]);

        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"a b/c.txt"), "spaced path parsed from +++ b/: {paths:?}");
    }

    #[test]
    fn file_diff_path_derivation_rules() {
        // +++ b/ wins (add/modify).
        assert_eq!(
            file_diff_path("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@\n"),
            "x"
        );
        // Delete: +++ /dev/null falls back to --- a/ (the old path).
        assert_eq!(
            file_diff_path("diff --git a/gone b/gone\n--- a/gone\n+++ /dev/null\n@@\n"),
            "gone"
        );
        // Neither +++/--- present (mode-only): fall back to the header " b/" split.
        assert_eq!(
            file_diff_path("diff --git a/m b/m\nold mode 100644\nnew mode 100755\n"),
            "m"
        );
        // A path with a space: the header split is wrong, but +++ b/ is exact.
        assert_eq!(
            file_diff_path("diff --git a/a b/c b/a b/c\n--- a/a b/c\n+++ b/a b/c\n@@\n"),
            "a b/c"
        );
    }

    #[test]
    fn diff_over_the_byte_cap_drops_whole_sections_with_a_note() {
        // Two big files, together over 1 MiB: the cap must drop a whole section
        // (never a truncated `diff --git` fragment) and note the drop.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        git(tmp.path(), &["switch", "-c", "feature"]);
        let big = "x\n".repeat(600 * 1024); // ~1.2 MiB each once diffed
        std::fs::write(tmp.path().join("big1.txt"), &big).unwrap();
        std::fs::write(tmp.path().join("big2.txt"), &big).unwrap();
        git(tmp.path(), &["add", "-A"]);
        git(tmp.path(), &["commit", "-m", "two big files"]);

        let files = diff_files_vs_default_branch(tmp.path().to_str().unwrap()).unwrap();
        // Every retained section is a whole diff (starts at its own header).
        for f in &files {
            assert!(
                f.text.starts_with("diff --git "),
                "no section is a truncated fragment: {:?}",
                &f.text[..f.text.len().min(40)]
            );
        }
        let joined: String = files.iter().map(|f| f.text.as_str()).collect();
        assert!(joined.contains("diff truncated"), "the drop is noted: {joined:.80}");
    }

    // --- pr_statuses ---

    /// A `gh` stub whose `pr list` prints the given JSON array verbatim (and
    /// fails any other subcommand, so a stray call is caught).
    fn gh_list_stub(path: &Path, json: &str) {
        write_stub(
            path,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = pr ] && [ \"$2\" = list ]; then\n  cat <<'JSON'\n{json}\nJSON\n  exit 0\nfi\nexit 1\n"
            ),
        );
    }

    #[test]
    fn pr_statuses_parses_states_checks_and_reviews() {
        // One repo, many branches: a single `gh pr list` returns them all, keyed
        // by headRefName. Each branch exercises a distinct combination.
        let json = r#"[
          {"number":1,"headRefName":"pass","state":"OPEN","url":"https://x/1","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"conclusion":"SUCCESS","status":"COMPLETED"},{"state":"SUCCESS"}]},
          {"number":2,"headRefName":"fail","state":"OPEN","url":"https://x/2","reviewDecision":"CHANGES_REQUESTED",
           "statusCheckRollup":[{"conclusion":"SUCCESS","status":"COMPLETED"},{"conclusion":"FAILURE","status":"COMPLETED"}]},
          {"number":3,"headRefName":"pending","state":"OPEN","url":"https://x/3","reviewDecision":"REVIEW_REQUIRED",
           "statusCheckRollup":[{"conclusion":null,"status":"IN_PROGRESS"}]},
          {"number":4,"headRefName":"merged","state":"MERGED","url":"https://x/4","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"conclusion":"SUCCESS","status":"COMPLETED"}]},
          {"number":5,"headRefName":"empty","state":"OPEN","url":"https://x/5","reviewDecision":"",
           "statusCheckRollup":[]},
          {"number":6,"headRefName":"closed","state":"CLOSED","url":"https://x/6","reviewDecision":null,
           "statusCheckRollup":[{"state":"ERROR"}]},
          {"number":7,"headRefName":"statusctx-pending","state":"OPEN","url":"https://x/7","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"state":"PENDING"}]},
          {"number":8,"headRefName":"neutral","state":"OPEN","url":"https://x/8","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"conclusion":"NEUTRAL","status":"COMPLETED"},{"conclusion":"SKIPPED","status":"COMPLETED"}]},
          {"number":9,"headRefName":"statusctx-fail","state":"OPEN","url":"https://x/9","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"state":"FAILURE"}]}
        ]"#;
        let tmp = TempDir::new().unwrap();
        let gh = tmp.path().join("gh");
        gh_list_stub(&gh, json);
        let m = pr_statuses_with(tmp.path().to_str().unwrap(), gh.to_str().unwrap(), &[]);

        assert_eq!(m.len(), 9);

        let pass = &m["pass"];
        assert_eq!(pass.number, 1);
        assert_eq!(pass.state, PrState::Open);
        assert_eq!(pass.checks, PrChecks::Passing);
        assert_eq!(pass.review, PrReview::Approved);
        assert_eq!(pass.url, "https://x/1");

        // A failure anywhere in the rollup wins over passing checks.
        assert_eq!(m["fail"].checks, PrChecks::Failing);
        assert_eq!(m["fail"].review, PrReview::ChangesRequested);

        // A null conclusion (not-yet-complete CheckRun) reads as pending.
        assert_eq!(m["pending"].checks, PrChecks::Pending);
        assert_eq!(m["pending"].review, PrReview::ReviewRequired);

        assert_eq!(m["merged"].state, PrState::Merged);

        // An empty rollup → no checks; an empty reviewDecision → no review.
        assert_eq!(m["empty"].checks, PrChecks::None);
        assert_eq!(m["empty"].review, PrReview::None);

        // A non-open/merged state is Closed; a StatusContext ERROR is a failure;
        // a null reviewDecision → no review.
        assert_eq!(m["closed"].state, PrState::Closed);
        assert_eq!(m["closed"].checks, PrChecks::Failing);
        assert_eq!(m["closed"].review, PrReview::None);

        // A StatusContext PENDING (no conclusion field at all) reads as pending.
        assert_eq!(m["statusctx-pending"].checks, PrChecks::Pending);

        // NEUTRAL/SKIPPED are benign completed conclusions — not failing, not
        // pending, so a rollup of only those is Passing.
        assert_eq!(m["neutral"].checks, PrChecks::Passing);

        // A StatusContext state FAILURE (distinct literal from ERROR) is a failure.
        assert_eq!(m["statusctx-fail"].checks, PrChecks::Failing);
    }

    #[test]
    fn pr_statuses_dedupes_reused_branch_to_the_open_pr() {
        // Same headRefName across two PRs (an old merged one and a new open one):
        // the OPEN PR must win regardless of gh's list order.
        let json = r#"[
          {"number":20,"headRefName":"kommand0/feat","state":"OPEN","url":"https://x/20","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"conclusion":"SUCCESS","status":"COMPLETED"}]},
          {"number":9,"headRefName":"kommand0/feat","state":"MERGED","url":"https://x/9","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"conclusion":"SUCCESS","status":"COMPLETED"}]}
        ]"#;
        let tmp = TempDir::new().unwrap();
        let gh = tmp.path().join("gh");
        gh_list_stub(&gh, json);
        let m = pr_statuses_with(tmp.path().to_str().unwrap(), gh.to_str().unwrap(), &[]);
        assert_eq!(m["kommand0/feat"].number, 20, "the open PR wins over the merged one");
        assert_eq!(m["kommand0/feat"].state, PrState::Open);
    }

    #[test]
    fn pr_statuses_failing_beats_pending() {
        // Precedence guard: a failure and a still-running check together → Failing.
        let json = r#"[
          {"number":9,"headRefName":"br","state":"OPEN","url":"https://x/9","reviewDecision":"APPROVED",
           "statusCheckRollup":[{"conclusion":null,"status":"QUEUED"},{"conclusion":"TIMED_OUT","status":"COMPLETED"}]}
        ]"#;
        let tmp = TempDir::new().unwrap();
        let gh = tmp.path().join("gh");
        gh_list_stub(&gh, json);
        let m = pr_statuses_with(tmp.path().to_str().unwrap(), gh.to_str().unwrap(), &[]);
        assert_eq!(m["br"].checks, PrChecks::Failing);
    }

    #[test]
    fn pr_url_returns_the_url_or_ghs_reason() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_str().unwrap();
        let gh = tmp.path().join("gh");
        write_stub(&gh, "#!/bin/sh\n[ \"$1 $2\" = \"pr view\" ] && echo https://x/5\n");
        assert_eq!(pr_url_with(dir, gh.to_str().unwrap()), Ok("https://x/5".to_string()));
        write_stub(&gh, "#!/bin/sh\necho 'no pull requests found for branch \"b\"' >&2\nexit 1\n");
        assert_eq!(
            pr_url_with(dir, gh.to_str().unwrap()),
            Err("no pull requests found for branch \"b\"".to_string())
        );
        assert!(pr_url_with(dir, "/nonexistent/definitely/not/gh").is_err());
    }

    #[test]
    fn pr_statuses_looks_up_missing_branches_among_own_prs() {
        // A busy repo: `mine` isn't among the newest PRs, only in `--author @me`.
        let tmp = TempDir::new().unwrap();
        let gh = tmp.path().join("gh");
        write_stub(
            &gh,
            "#!/bin/sh\necho \"$*\" >> \"$0.args\"\ncase \"$*\" in\n  *--author*) echo '[{\"number\":7,\"headRefName\":\"mine\",\"state\":\"OPEN\",\"url\":\"https://x/7\"}]' ;;\n  *) echo '[{\"number\":9,\"headRefName\":\"other\",\"state\":\"OPEN\",\"url\":\"https://x/9\"}]' ;;\nesac\n",
        );
        let dir = tmp.path().to_str().unwrap();
        let m = pr_statuses_with(dir, gh.to_str().unwrap(), &["mine".into(), "other".into()]);
        assert_eq!(m["mine"].url, "https://x/7");
        assert_eq!(m["other"].number, 9);
        // Every wanted branch found: no second call.
        let calls = || std::fs::read_to_string(tmp.path().join("gh.args")).unwrap().lines().count();
        assert_eq!(calls(), 2);
        pr_statuses_with(dir, gh.to_str().unwrap(), &["other".into()]);
        assert_eq!(calls(), 3);
    }

    #[test]
    fn pr_statuses_is_empty_when_gh_missing() {
        let tmp = TempDir::new().unwrap();
        let m = pr_statuses_with(tmp.path().to_str().unwrap(), "/nonexistent/definitely/not/gh", &[]);
        assert!(m.is_empty(), "a missing gh yields an empty map, never a panic");
    }

    #[test]
    fn pr_statuses_is_empty_on_gh_failure() {
        // gh present but exits non-zero (e.g. not a gh repo / not authed).
        let tmp = TempDir::new().unwrap();
        let gh = tmp.path().join("gh");
        write_stub(&gh, "#!/bin/sh\nexit 1\n");
        let m = pr_statuses_with(tmp.path().to_str().unwrap(), gh.to_str().unwrap(), &[]);
        assert!(m.is_empty());
    }

    // --- issue_branch ---

    /// Every gh stub below starts with this line: ONE line per invocation
    /// appended to `<stub>.args`, holding the whole argv plus the three env vars
    /// `run_gh` must neutralise, so every argv assertion ends in ` [][0][]`.
    /// `${VAR-UNSET}` distinguishes "unset" from "set to empty", so dropping an
    /// `.env()` call fails the assertion. "gh was never called" = the file is
    /// ABSENT.
    const GH_ARGS_LINE: &str = "printf '%s [%s][%s][%s]\\n' \"$*\" \
        \"${GH_FORCE_TTY-UNSET}\" \"${CLICOLOR_FORCE-UNSET}\" \"${GH_REPO-UNSET}\" >> \"$0.args\"\n";

    /// A `gh issue develop` stub: prints `list` for any argv containing
    /// `--list`, the accented title `Ajándék` for `issue view` (so the create
    /// argv shows the fold: `--name <n>-ajandek`), `create` otherwise. List and
    /// create go through `printf '%s'` from a single-quoted literal, so a real
    /// TAB stays a tab and a `%` in a URL can't be eaten.
    fn gh_issue_stub(path: &Path, list: &str, create: &str) {
        write_stub(
            path,
            &format!(
                "#!/bin/sh\n{GH_ARGS_LINE}case \"$*\" in\n  *--list*) printf '%s' '{list}' ;;\n  \"issue view\"*) printf 'Ajándék\\n' ;;\n  *) printf '%s' '{create}' ;;\nesac\nexit 0\n"
            ),
        );
    }

    /// A real `origin` plus a clone of it, following
    /// `cleanup_refuses_default_branch_via_origin_head`. Origin is a local path,
    /// so `origin_slug` is `None` and no `--repo` lands in the argv (pinning has
    /// its own test). Pushes only land on branches origin hasn't checked out, so
    /// its being non-bare is fine.
    pub(crate) fn issue_fixture(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let origin = tmp.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        init_repo(&origin);
        let clone = tmp.join("clone");
        git(tmp, &["clone", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        // A clone inherits no commit identity, and several rows commit locally.
        git(&clone, &["config", "user.email", "t@t"]);
        git(&clone, &["config", "user.name", "t"]);
        git(&clone, &["config", "commit.gpgsign", "false"]);
        git(&clone, &["config", "core.logAllRefUpdates", "true"]);
        (origin, clone)
    }

    pub(crate) fn rev_parse(dir: &Path, rev: &str) -> String {
        let out = Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "rev-parse", rev])
            .output()
            .unwrap();
        assert!(out.status.success(), "rev-parse {rev} failed in {}", dir.display());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// The stub's recorded argv lines, empty when gh was never invoked.
    fn gh_args(gh: &Path) -> Vec<String> {
        std::fs::read_to_string(format!("{}.args", gh.display()))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn issue_ref_detection() {
        let cases: &[(&str, bool)] = &[
            ("123", true),
            ("#123", true),
            ("https://github.com/o/r/issues/123", true),
            ("http://github.com/o/r/issues/123", true),
            ("github.com/o/r/issues/123", true),
            ("https://github.com/o/r/issues/123/", true),
            ("https://github.com/o/r/issues/123?x=1", true),
            ("https://github.com/o/r/issues/123#issuecomment-4", true),
            // Owner and repo both named `issues`: only the LAST `/issues/` may
            // separate, or this reads as a 1-segment head and is rejected.
            ("https://github.com/issues/issues/issues/7", true),
            // Userinfo in the authority: reads as github.com, dials evil.host.
            ("github.com@evil.host/o/r/issues/1", false),
            ("https:///o/r/issues/1", false),
            ("https://github.com//r/issues/1", false),
            ("https://github.com/o//issues/1", false),
            ("https://github.com/o/r/issues/r/issues/123", false),
            ("https://github.com/o/r/issues/abc", false),
            ("feat/123", false),
            ("123-fix", false),
            ("", false),
            ("abc", false),
            ("#", false),
            ("   ", false),
            ("12 3", false),
        ];
        for (input, want) in cases {
            assert_eq!(is_issue_ref(input), *want, "{input:?}");
        }
    }

    #[test]
    fn branch_names_git_could_reinterpret_are_rejected() {
        // Slashes are fine: a linked branch is routinely `feat/123-x`, and the
        // reuse path has to accept whatever name the existing branch carries.
        let cases: &[(&str, bool)] = &[
            ("123-fix-it", true),
            ("kommand0/legacy", true),
            // Accept side: shapes GitHub really generates. An interior dot is
            // one character away from the `a.`/`a..` rejections, and a `HEAD`
            // PREFIX must not be caught by the `HEAD` rule.
            ("42-bump-to-v1.2.3", true),
            ("123-Fix-It", true),
            ("release/1.0", true),
            ("HEADer", true),
            ("", false),
            // Fetching `+refs/heads/HEAD:refs/remotes/origin/HEAD` writes
            // THROUGH the symref and moves local `origin/<default>`.
            ("HEAD", false),
            ("@", false),
            ("-evil", false),
            ("a..b", false),
            ("a/", false),
            ("/a", false),
            ("a//b", false),
            ("a.", false),
            ("a@{0}", false),
            ("a:b", false),
            ("a^", false),
            ("a~1", false),
            ("a?b", false),
            ("a*b", false),
            ("a[b", false),
            ("a\\b", false),
            ("a b", false),
            ("a\u{1}b", false),
        ];
        for (input, want) in cases {
            assert_eq!(is_valid_branch_name(input), *want, "{input:?}");
        }
    }

    #[test]
    fn a_gh_path_survives_the_shell_that_runs_the_credential_helper() {
        // git runs a `!`-prefixed helper through sh, so the path has to come out
        // the other side byte for byte.
        for raw in ["/plain/gh", "/with space/gh", "/quote'and$dollar/gh"] {
            let out = Command::new("sh")
                .args(["-c", &format!("printf '%s' {}", shell_quote(raw))])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), raw);
        }
    }

    #[test]
    fn issue_branch_pins_gh_to_origin_and_gates_urls() {
        const PIN7: &str = "issue develop --list --repo github.com/o/r -- 7 [][0][]";
        let url7 = "https://github.com/o/r/issues/7";
        let mismatch = "points at github.com/other/repo, but this repo's origin is github.com/o/r";
        // (origin url, None means no `remote add` at all; issue ref; expected
        // `.args` lines, empty means gh was never invoked; expected error)
        let rows: &[(Option<&str>, &str, &[&str], &str)] = &[
            // A bare number must be pinned too: every other accept row is a
            // URL, so without this one the pin could live in the URL branch only.
            (
                Some("https://github.com/o/r.git"),
                "123",
                &["issue develop --list --repo github.com/o/r -- 123 [][0][]"],
                "MARKER-NOPE",
            ),
            (Some("https://github.com/o/r.git"), url7, &[PIN7], "MARKER-NOPE"),
            (Some("git@github.com:o/r.git"), url7, &[PIN7], "MARKER-NOPE"),
            (Some("ssh://git@github.com/o/r.git"), url7, &[PIN7], "MARKER-NOPE"),
            (Some("https://github.com/o/r/"), url7, &[PIN7], "MARKER-NOPE"),
            (Some("https://GitHub.com/O/R.git"), url7, &[PIN7], "MARKER-NOPE"),
            (
                Some("https://github.com/Owner/Repo.git"),
                "https://GitHub.com/Owner/Repo/issues/7",
                &["issue develop --list --repo github.com/owner/repo -- 7 [][0][]"],
                "MARKER-NOPE",
            ),
            // GHES: the host prefix is what keeps a non-github.com install
            // working, so the pin must carry it.
            (
                Some("https://ghe.corp/o/r.git"),
                "https://ghe.corp/o/r/issues/7",
                &["issue develop --list --repo ghe.corp/o/r -- 7 [][0][]"],
                "MARKER-NOPE",
            ),
            // `#123` is handed to gh as bare digits: the `#` is a fragment
            // marker in a URL and a comment character in a shell.
            (
                Some("https://github.com/o/r.git"),
                "#123",
                &["issue develop --list --repo github.com/o/r -- 123 [][0][]"],
                "MARKER-NOPE",
            ),
            (
                Some("https://github.com/o/r.git"),
                "https://github.com/other/repo/issues/7",
                &[],
                mismatch,
            ),
            (None, url7, &[], "Pass the issue number instead"),
            // An explicit port belongs to the host (GitHub documents SSH over
            // 443), so the pin survives it.
            (
                Some("ssh://git@github.com:443/o/r.git"),
                url7,
                &[PIN7],
                "MARKER-NOPE",
            ),
            // A GHES on a nonstandard port gates its own issue URL through, and
            // the port SURVIVES into the pin: `gh --repo host:port/o/r` dials
            // that port (verified against gh 2.101), so dropping it would send
            // the lookup to 443 instead.
            (
                Some("https://ghe.corp:8443/o/r.git"),
                "https://ghe.corp:8443/o/r/issues/7",
                &["issue develop --list --repo ghe.corp:8443/o/r -- 7 [][0][]"],
                "MARKER-NOPE",
            ),
            // An http(s) port is part of the API endpoint, an ssh one is
            // transport-only: `ssh://…:2222` must still pin the bare host, or gh
            // would dial an endpoint that serves no API.
            (
                Some("ssh://git@ghe.corp:2222/o/r.git"),
                "https://ghe.corp/o/r/issues/7",
                &["issue develop --list --repo ghe.corp/o/r -- 7 [][0][]"],
                "MARKER-NOPE",
            ),
            // The port is part of the identity, so a portless URL against a
            // ported origin is a different host and must not gate through.
            (
                Some("https://ghe.corp:8443/o/r.git"),
                "https://ghe.corp/o/r/issues/7",
                &[],
                "but this repo's origin is ghe.corp:8443/o/r",
            ),
            // The scp shape has no port, so `:2222/o/r` is a PATH with three
            // segments: not an owner/repo URL, nothing to gate or pin.
            (Some("git@github.com:2222/o/r.git"), url7, &[], "Pass the issue number instead"),
            (
                Some("https://user:token@github.com/o/r.git"),
                "https://github.com/other/repo/issues/7",
                &[],
                mismatch,
            ),
        ];
        for (i, (origin, reference, want_args, want_err)) in rows.iter().enumerate() {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            if let Some(o) = origin {
                git(&repo, &["remote", "add", "origin", o]);
            }
            let gh = tmp.path().join("gh");
            // Records the argv, then fails before any network call or fetch.
            write_stub(
                &gh,
                &format!("#!/bin/sh\n{GH_ARGS_LINE}printf 'MARKER-NOPE\\n' >&2\nexit 1\n"),
            );
            let err = issue_branch_with(repo.to_str().unwrap(), reference, gh.to_str().unwrap())
                .unwrap_err();
            assert!(err.contains(want_err), "row {i}: expected {want_err:?}, got: {err}");
            assert!(!err.contains("token"), "row {i}: leaked the origin's credentials: {err}");
            assert_eq!(gh_args(&gh), *want_args, "row {i}: gh argv");
        }

        // The create call carries the pin too: it is the irreversible remote
        // write. `--list` succeeds with no rows, then the create fails before
        // the fetch, so this row needs no real origin either.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["remote", "add", "origin", "https://github.com/o/r.git"]);
        let gh = tmp.path().join("gh");
        write_stub(
            &gh,
            &format!(
                "#!/bin/sh\n{GH_ARGS_LINE}case \"$*\" in\n  *--list*) exit 0 ;;\n  *) printf 'MARKER-NOPE\\n' >&2; exit 1 ;;\nesac\n"
            ),
        );
        let err =
            issue_branch_with(repo.to_str().unwrap(), "123", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("MARKER-NOPE"), "the create failure surfaces: {err}");
        // The title lookup is pinned too, and its failure here (the stub fails
        // everything but `--list`) leaves the naming to GitHub: no `--name`.
        assert_eq!(
            gh_args(&gh),
            [
                "issue develop --list --repo github.com/o/r -- 123 [][0][]",
                "issue view --json title --jq .title --repo github.com/o/r -- 123 [][0][]",
                "issue develop --repo github.com/o/r -- 123 [][0][]",
            ]
        );
    }

    #[test]
    fn issue_branch_name_is_github_shaped_without_accents() {
        assert_eq!(
            issue_branch_name("359", "Frizbi ajándék hiányzik 4 db azonos tálcás rendelésnél"),
            Some("359-frizbi-ajandek-hianyzik-4-db-azonos-talcas-rendelesnel".to_string())
        );
        assert_eq!(
            issue_branch_name("7", "  Fix: the (thing)!  "),
            Some("7-fix-the-thing".to_string()),
            "punctuation runs fold to one dash, none at the ends"
        );
        assert_eq!(issue_branch_name("7", "🚀 …"), None, "no usable word: GitHub names it");
        let long = issue_branch_name("7", &"word ".repeat(30)).unwrap();
        assert!(long.len() <= 62 && long.ends_with("word"), "capped at a word boundary: {long}");
    }

    #[test]
    fn issue_branch_reuses_and_always_refetches_the_linked_branch() {
        // The clone carries the tracking ref at A; origin then moves the linked
        // branch on to B. A "fetch only if the ref is missing" implementation
        // leaves the worktree silently behind origin, so assert the OID.
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        git(&origin, &["branch", "123-linked", "HEAD"]);
        git(&clone, &["fetch", "origin"]);
        let a = rev_parse(&clone, "refs/remotes/origin/123-linked");
        std::fs::write(origin.join("b.txt"), "b").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "b"]);
        git(&origin, &["branch", "-f", "123-linked", "HEAD"]);
        let b = rev_parse(&origin, "refs/heads/123-linked");
        assert_ne!(a, b, "origin really moved on");

        let gh = tmp.path().join("gh");
        gh_issue_stub(&gh, "123-linked\thttps://github.com/o/r/tree/123-linked\n", "");
        let got = issue_branch_with(clone.to_str().unwrap(), "123", gh.to_str().unwrap()).unwrap();
        assert_eq!(got, IssueBranch { branch: "123-linked".to_string(), reused: true });
        assert_eq!(
            rev_parse(&clone, "refs/remotes/origin/123-linked"),
            b,
            "the tracking ref was re-fetched, not left stale at A"
        );
        assert_eq!(gh_args(&gh), ["issue develop --list -- 123 [][0][]"]);
    }

    #[test]
    fn issue_branch_parses_the_created_branch_name() {
        // (the create stub's stdout, the branch it should yield or an error
        // fragment).
        let rows: &[(&str, Result<&str, &str>)] = &[
            ("github.com/o/r/tree/123-fix-it\n", Ok("123-fix-it")),
            // A slash is legal in a linked branch name, and common once a repo
            // uses prefixes.
            ("github.com/o/r/tree/feat/123-fix-it\n", Ok("feat/123-fix-it")),
            // The LAST `/tree/` separates, so a repo named `tree` still parses.
            ("github.com/o/tree/tree/123-fix-it\n", Ok("123-fix-it")),
            ("github.com/o/r/tree/-evil\n", Err("unusable branch name")),
            ("github.com/o/r/tree/a..b\n", Err("unusable branch name")),
            ("no tree url here\n", Err("no tree url here")),
        ];
        for (stdout, want) in rows {
            let tmp = TempDir::new().unwrap();
            let (origin, clone) = issue_fixture(tmp.path());
            // gh would have created this on origin; the Err rows never get here.
            if let Ok(branch) = want {
                git(&origin, &["branch", branch, "HEAD"]);
            }
            let gh = tmp.path().join("gh");
            gh_issue_stub(&gh, "", stdout);
            let got = issue_branch_with(clone.to_str().unwrap(), "123", gh.to_str().unwrap());
            match want {
                Ok(branch) => {
                    assert_eq!(
                        got,
                        Ok(IssueBranch { branch: (*branch).to_string(), reused: false }),
                        "{stdout:?}"
                    );
                    assert_eq!(
                        gh_args(&gh),
                        [
                            "issue develop --list -- 123 [][0][]",
                            "issue view --json title --jq .title -- 123 [][0][]",
                            "issue develop --name 123-ajandek -- 123 [][0][]",
                        ],
                        "no --base, the name is the folded title, and the create call really ran"
                    );
                    assert_eq!(
                        rev_parse(&clone, &format!("refs/remotes/origin/{branch}")),
                        rev_parse(&origin, &format!("refs/heads/{branch}")),
                        "the create path fetches too"
                    );
                }
                Err(fragment) => {
                    let err = got.unwrap_err();
                    assert!(err.contains(fragment), "{stdout:?}: got {err}");
                }
            }
        }

        // The reuse path runs the same gate, so cover its call site too.
        let tmp = TempDir::new().unwrap();
        let (_origin, clone) = issue_fixture(tmp.path());
        let gh = tmp.path().join("gh");
        gh_issue_stub(&gh, "-evil\thttps://github.com/o/r/tree/-evil\n", "");
        let err =
            issue_branch_with(clone.to_str().unwrap(), "123", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("unusable branch name"), "the reuse path gates too: {err}");
    }

    #[test]
    fn a_local_branch_blocks_only_when_it_is_behind_or_diverged() {
        // Origin's linked branch is at B (parent A). Only a local branch that
        // already contains B may be adopted.
        let cases =
            [("at origin", true), ("ahead", true), ("behind", false), ("diverged", false)];
        for (case, want_ok) in cases {
            let tmp = TempDir::new().unwrap();
            let (origin, clone) = issue_fixture(tmp.path());
            let a = rev_parse(&origin, "HEAD");
            std::fs::write(origin.join("b.txt"), "b").unwrap();
            git(&origin, &["add", "."]);
            git(&origin, &["commit", "-m", "b"]);
            let b = rev_parse(&origin, "HEAD");
            git(&origin, &["branch", "123-linked", &b]);
            // "behind" deliberately leaves the tracking ref absent: the refusal
            // can then only come from the fetch having run FIRST, which is the
            // whole reason the fetch is unconditional.
            if case != "behind" {
                git(&clone, &["fetch", "origin"]);
            }
            match case {
                "at origin" => git(&clone, &["branch", "123-linked", &b]),
                // The routine case: a deleted workspace left its branch behind
                // with unpushed work on top.
                "ahead" => {
                    git(&clone, &["switch", "-c", "123-linked", &b]);
                    std::fs::write(clone.join("c.txt"), "c").unwrap();
                    git(&clone, &["add", "."]);
                    git(&clone, &["commit", "-m", "unpushed"]);
                    git(&clone, &["switch", "main"]);
                }
                "behind" => git(&clone, &["branch", "123-linked", &a]),
                _ => {
                    std::fs::write(clone.join("d.txt"), "d").unwrap();
                    git(&clone, &["add", "."]);
                    git(&clone, &["commit", "-m", "elsewhere"]);
                    git(&clone, &["branch", "123-linked", "HEAD"]);
                }
            }
            let gh = tmp.path().join("gh");
            gh_issue_stub(&gh, "123-linked\thttps://github.com/o/r/tree/123-linked\n", "");
            let got = issue_branch_with(clone.to_str().unwrap(), "123", gh.to_str().unwrap());
            if want_ok {
                let want = IssueBranch { branch: "123-linked".to_string(), reused: true };
                assert_eq!(got, Ok(want), "{case}");
            } else {
                let err = got.unwrap_err();
                assert!(err.contains("origin/123-linked"), "{case}: {err}");
            }
        }
    }

    #[test]
    fn an_unpinnable_origin_next_to_another_remote_refuses_before_gh_runs() {
        // Unpinned, gh scores every remote and `upstream` beats `origin`, so in a
        // fork checkout the create would land on a repo the user never named.
        // Refuse while nothing has been written yet.
        for with_origin in [true, false] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            if with_origin {
                // A local path: a real remote, but not an owner/repo URL.
                git(&repo, &["remote", "add", "origin", tmp.path().to_str().unwrap()]);
            }
            git(&repo, &["remote", "add", "upstream", "https://github.com/o/r.git"]);
            let gh = tmp.path().join("gh");
            write_stub(&gh, &format!("#!/bin/sh\n{GH_ARGS_LINE}exit 0\n"));
            let err = issue_branch_with(repo.to_str().unwrap(), "123", gh.to_str().unwrap())
                .unwrap_err();
            assert!(err.contains("upstream"), "names the remote gh might pick: {err}");
            assert!(gh_args(&gh).is_empty(), "origin {with_origin}: gh never ran");
        }
    }

    #[test]
    fn a_fork_checkout_with_a_pinnable_origin_is_not_refused() {
        // origin + upstream is exactly what the pin is for: gh is told the repo,
        // so there is nothing left to guess and the lookup must go through.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["remote", "add", "origin", "https://github.com/o/r.git"]);
        git(&repo, &["remote", "add", "upstream", "https://github.com/up/r.git"]);
        let gh = tmp.path().join("gh");
        write_stub(&gh, &format!("#!/bin/sh\n{GH_ARGS_LINE}printf 'MARKER-NOPE\\n' >&2\nexit 1\n"));
        let err =
            issue_branch_with(repo.to_str().unwrap(), "123", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("MARKER-NOPE"), "gh ran and its own failure surfaced: {err}");
        assert_eq!(gh_args(&gh), ["issue develop --list --repo github.com/o/r -- 123 [][0][]"]);
    }

    /// An origin and a `clone --single-branch` of its `main`.
    fn single_branch_fixture(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let origin = tmp.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        init_repo(&origin);
        let clone = tmp.join("clone");
        git(
            tmp,
            &[
                "clone",
                "--single-branch",
                "--branch",
                "main",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        (origin, clone)
    }

    /// The repo's `remote.origin.fetch` refspecs.
    pub(crate) fn fetch_specs(dir: &Path) -> Vec<String> {
        let out = Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "config", "--get-all", "remote.origin.fetch"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()
    }

    /// The remote-tracking branch `branch` tracks, e.g. `origin/feat`.
    fn upstream_of(dir: &Path, branch: &str) -> String {
        let out = Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "rev-parse", "--abbrev-ref"])
            .arg(format!("{branch}@{{upstream}}"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Check `branch` out into a new worktree named `ws`; the branch it landed on.
    fn checkout(dir: &Path, base: &Path, ws: &str, branch: &str) -> String {
        match crate::worktree::create_worktree_from_branch(
            dir.to_str().unwrap(),
            "repo",
            ws,
            base,
            branch,
        ) {
            crate::worktree::WorktreeResult::Created { branch_name, .. } => branch_name,
            crate::worktree::WorktreeResult::Fallback { reason } => {
                panic!("checking out {branch} must succeed: {reason}")
            }
        }
    }

    #[test]
    fn a_single_branch_clone_still_adopts_the_linked_branch() {
        // `clone --single-branch` maps one branch, so the tracking ref we fetch
        // is covered by no refspec and `worktree add --track` dies with
        // "not a branch": the checkout must add the branch to the remote.
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = single_branch_fixture(tmp.path());
        git(&origin, &["branch", "123-linked", "HEAD"]);
        let before = fetch_specs(&clone);
        let gh = tmp.path().join("gh");
        gh_issue_stub(&gh, "123-linked\thttps://github.com/o/r/tree/123-linked\n", "");
        let dir = clone.to_str().unwrap();
        let got = issue_branch_with(dir, "123", gh.to_str().unwrap()).unwrap();
        assert_eq!(got.branch, "123-linked");
        assert_eq!(fetch_specs(&clone), before, "resolving the issue leaves the config alone");

        let branch = checkout(&clone, &tmp.path().join("state"), "ws", &got.branch);
        assert_eq!(branch, "123-linked", "adopted the linked branch");
        let added: Vec<String> = fetch_specs(&clone).into_iter().filter(|l| l.contains("123-linked")).collect();
        assert_eq!(added, ["+refs/heads/123-linked*:refs/remotes/origin/123-linked*"]);
    }

    #[test]
    fn a_missing_linked_branch_leaves_a_single_branch_config_alone() {
        // A refspec for a branch origin doesn't have breaks every later plain
        // `git fetch` with "couldn't find remote ref".
        let tmp = TempDir::new().unwrap();
        let (_origin, clone) = single_branch_fixture(tmp.path());
        let before = fetch_specs(&clone);
        let gh = tmp.path().join("gh");
        gh_issue_stub(&gh, "123-gone\thttps://github.com/o/r/tree/123-gone\n", "");
        let err =
            issue_branch_with(clone.to_str().unwrap(), "123", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("couldn't fetch"), "{err}");
        assert_eq!(fetch_specs(&clone), before);
    }

    #[test]
    fn ensure_branch_fetched_fetches_an_origin_only_branch() {
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        // Created after the clone, so the clone has never seen them.
        for b in ["cat-bot/run-1", "feat/b"] {
            git(&origin, &["checkout", "-q", "-b", b, "main"]);
            std::fs::write(origin.join("b.txt"), b).unwrap();
            git(&origin, &["add", "."]);
            git(&origin, &["commit", "-m", b]);
        }
        git(&origin, &["checkout", "-q", "main"]);
        let dir = clone.to_str().unwrap();
        let base = tmp.path().join("state");
        let specs = fetch_specs(&clone);
        for (i, (typed, local)) in [("cat-bot/run-1", "cat-bot/run-1"), ("origin/feat/b", "feat/b")]
            .into_iter()
            .enumerate()
        {
            assert!(needs_fetch(dir, typed), "{typed}");
            ensure_branch_fetched(dir, typed).unwrap();
            let tracking = format!("refs/remotes/origin/{local}");
            assert_eq!(rev_parse(&clone, &tracking), rev_parse(&origin, local), "{typed}");
            assert_eq!(checkout(&clone, &base, &format!("ws{i}"), typed), local);
            assert_eq!(upstream_of(&clone, local), format!("origin/{local}"));
        }
        assert_eq!(fetch_specs(&clone), specs, "a full clone's refspec covers it: no widening");
    }

    #[test]
    fn ensure_branch_fetched_in_a_single_branch_clone() {
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = single_branch_fixture(tmp.path());
        let before = fetch_specs(&clone);
        let dir = clone.to_str().unwrap();

        // A typo writes nothing, so plain `git fetch` keeps working.
        assert!(ensure_branch_fetched(dir, "ghost").is_err());
        assert_eq!(fetch_specs(&clone), before);
        git(&clone, &["fetch", "-q", "origin"]);

        git(&origin, &["branch", "late/b", "HEAD"]);
        ensure_branch_fetched(dir, "late/b").unwrap();
        assert_eq!(fetch_specs(&clone), before, "the fetch alone needs no widening");

        assert_eq!(checkout(&clone, &tmp.path().join("state"), "ws", "late/b"), "late/b");
        let mut want = before.clone();
        want.push("+refs/heads/late/b*:refs/remotes/origin/late/b*".to_string());
        assert_eq!(fetch_specs(&clone), want, "the checkout widens with a glob");

        // Origin deleting the branch must not break the next plain fetch.
        git(&origin, &["branch", "-D", "late/b"]);
        git(&clone, &["fetch", "-q", "origin"]);
    }

    #[test]
    fn ensure_branch_fetched_bypasses_the_linked_branch_shadow_check() {
        // `origin/alice/fix` is an explicit choice of origin's branch, even with
        // a remote `alice` that has a `fix` of its own.
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        git(&origin, &["checkout", "-q", "-b", "alice/fix"]);
        std::fs::write(origin.join("fix.txt"), "fix").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "fix"]);
        git(&origin, &["checkout", "-q", "main"]);
        let head = rev_parse(&clone, "HEAD");
        git(&clone, &["update-ref", "refs/remotes/alice/fix", &head]);
        assert_ne!(rev_parse(&origin, "alice/fix"), rev_parse(&clone, "refs/remotes/alice/fix"));

        ensure_branch_fetched(clone.to_str().unwrap(), "origin/alice/fix").unwrap();
        let base = tmp.path().join("state");
        assert_eq!(checkout(&clone, &base, "ws", "origin/alice/fix"), "alice/fix");
        assert_eq!(rev_parse(&clone, "refs/heads/alice/fix"), rev_parse(&origin, "alice/fix"));
    }

    #[test]
    fn ensure_branch_fetched_reports_a_missing_branch() {
        let tmp = TempDir::new().unwrap();
        let (_origin, clone) = issue_fixture(tmp.path());
        let err = ensure_branch_fetched(clone.to_str().unwrap(), "ghost").unwrap_err();
        assert!(err.contains("couldn't fetch ghost"), "{err}");
        assert!(err.contains("couldn't find remote ref"), "{err}");

        // An invalid name never reaches a fetch, origin or not.
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        init_repo(&plain);
        for bad in ["a..b", "origin/", ".hidden", "a/x.lock"] {
            let dir = clone.to_str().unwrap();
            assert!(!needs_fetch(dir, bad), "{bad}");
            let err = ensure_branch_fetched(dir, bad).unwrap_err();
            assert_eq!(err, format!("branch not found: {bad}"));
        }
        let dir = plain.to_str().unwrap();
        // No origin to ask: "not found", not git's "'origin' does not appear
        // to be a git repository".
        assert!(!needs_fetch(dir, "ghost"));
        assert_eq!(ensure_branch_fetched(dir, "ghost").unwrap_err(), "branch not found: ghost");
    }

    #[test]
    fn another_remotes_branch_is_never_fetched_from_origin() {
        // `upstream/x` names upstream's `x`: even with origin holding a branch
        // literally named `upstream/x`, kommand0 must not fetch that instead.
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        git(&origin, &["branch", "upstream/x", "HEAD"]);
        git(&clone, &["remote", "add", "upstream", origin.to_str().unwrap()]);
        let dir = clone.to_str().unwrap();
        for typed in ["upstream/x", "upstream/HEAD"] {
            assert!(!needs_fetch(dir, typed), "{typed}");
        }
        assert_eq!(ensure_branch_fetched(dir, "upstream/x").unwrap_err(), "branch not found: upstream/x");
        assert!(!crate::worktree::verify_ref(dir, "refs/remotes/origin/upstream/x"), "nothing fetched");
        // `origin/...` stays origin's, whatever other remotes exist.
        assert!(needs_fetch(dir, "origin/upstream/x"));
    }

    #[test]
    fn a_proven_gh_host_gets_the_helper_whatever_the_guess() {
        // The issue path's pinned gh call succeeding proves the host, as for a
        // GHES origin authenticated only by GH_ENTERPRISE_TOKEN. `.invalid`:
        // no developer's gh is logged in there.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        git(tmp.path(), &["remote", "add", "origin", "https://ghe.corp.invalid/o/r.git"]);
        let dir = tmp.path().to_str().unwrap();
        assert_eq!(
            gh_credential_helper(dir, "/bin/gh", Some("ghe.corp.invalid")).as_deref(),
            Some("credential.https://ghe.corp.invalid.helper=!'/bin/gh' auth git-credential")
        );
        if std::env::var_os("GH_HOST").is_none() {
            assert_eq!(gh_credential_helper(dir, "/bin/gh", None), None);
            // Proof for another host (origin repointed mid-lookup) is none.
            assert_eq!(gh_credential_helper(dir, "/bin/gh", Some("ghe.other.invalid")), None);
        }
    }

    #[test]
    fn a_crafted_origin_host_never_reaches_the_helper_key() {
        // git splits `-c` at the first `=`, so a host carrying one would turn
        // the rest into a helper command. Proven or not, such a host gets none.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        git(tmp.path(), &["remote", "add", "origin", "https://github.com/o/r.git"]);
        let dir = tmp.path().to_str().unwrap();
        // (origin url, the helper key's host, None for no helper)
        let rows = [
            ("https://github.com/o/r.git", Some("github.com")),
            ("https://ghe.corp.invalid:8443/o/r.git", Some("ghe.corp.invalid:8443")),
            ("https://x:tok@GitHub.com/o/r", Some("github.com")),
            ("git@github.com:o/r.git", Some("github.com")),
            ("https://evil.example/a@github.com:443.helper=!sh<x;/o/r", None),
            // An `@` in the path doesn't make github.com the host.
            ("https://evil.example/x@github.com/o/r", None),
            ("https://github.com:44x/o/r", None),
            // Parses to host `github.com:443.helper=!sh<x;`, whose name passes
            // gh_serves: only the plain-host check stops it.
            ("https://github.com:443.helper=!sh<x;/o/r", None),
            // git connects to evil.example for these.
            ("https://evil.example?@github.com/o/r", None),
            ("https://evil.example#@github.com/o/r", None),
            // Passes gh_serves (a GHE.com tenant), so only the name check stops it.
            ("https://x=y.ghe.com/o/r", None),
            // A password with an unencoded `/` must not leak into the slug.
            ("https://user:p/ss@github.com/o/r", None),
        ];
        for (url, host) in rows {
            git(tmp.path(), &["remote", "set-url", "origin", url]);
            let want = host.map(|h| format!("credential.https://{h}.helper=!'gh' auth git-credential"));
            // Claimed proven for whatever host origin parses to: a crafted one
            // is still refused.
            let parsed = origin_slug(dir).map(|(h, _)| h);
            assert_eq!(gh_credential_helper(dir, "gh", parsed.as_deref()), want, "{url}");
        }
    }

    #[test]
    fn gh_hosts_are_the_top_level_keys_of_hosts_yml() {
        let yml = "github.com:\n    users:\n        me:\n            oauth_token: x\n    \
                   git_protocol: https\n    user: me\n# a comment\n\"GHE.Corp.example\":\r\n    \
                   user: me\r\nacme.ghe.com:\n";
        assert_eq!(parse_gh_hosts(yml), ["github.com", "ghe.corp.example", "acme.ghe.com"]);
        assert!(parse_gh_hosts("").is_empty());
    }

    #[test]
    fn gh_lends_its_credentials_only_to_its_own_hosts() {
        let none: &[String] = &[];
        let logged_in = ["ghe.corp.example".to_string()];
        // (origin host, $GH_HOST, hosts gh is logged in to, gh's helper added)
        let rows: &[(&str, Option<&str>, &[String], bool)] = &[
            ("github.com", None, none, true),
            ("acme.ghe.com", None, none, true),
            ("ghe.corp.example", None, &logged_in, true),
            ("ghe.corp.example:8443", None, &logged_in, true),
            ("ghe.corp.example", Some("GHE.corp.example"), none, true),
            // gh would answer these with GH_ENTERPRISE_TOKEN.
            ("gitlab.example.com", None, none, false),
            ("gitlab.example.com", Some("ghe.corp.example"), &logged_in, false),
            // Deliberate: a GHES host gh only reaches through GH_ENTERPRISE_TOKEN
            // (no GH_HOST, no login) is indistinguishable from a GitLab one.
            // The issue path passes it as proven instead.
            ("ghe.corp.example", None, none, false),
            ("github.com.evil.example", None, none, false),
            ("notghe.com", None, none, false),
        ];
        for (host, gh_host, known, want) in rows {
            assert_eq!(gh_serves(host, *gh_host, known), *want, "{host} {gh_host:?}");
        }
    }

    #[test]
    fn a_head_alias_never_resolves_to_a_tracking_branch() {
        // Each resolves through the `origin/HEAD` symref (`head` does on macOS
        // by itself; the alias makes it so everywhere) and would silently check
        // out origin's default branch. The refusal names the alias, not "branch
        // not found": the ref is there.
        let tmp = TempDir::new().unwrap();
        let (_origin, clone) = issue_fixture(tmp.path());
        git(&clone, &["symbolic-ref", "refs/remotes/origin/head", "refs/remotes/origin/main"]);
        // Another remote's alias too (`upstream/head` IS `upstream/HEAD` on
        // a case-insensitive filesystem; the explicit symref makes it so here).
        git(&clone, &["symbolic-ref", "refs/remotes/upstream/HEAD", "refs/remotes/origin/main"]);
        git(&clone, &["symbolic-ref", "refs/remotes/upstream/head", "refs/remotes/origin/main"]);
        let rows = [
            ("origin/HEAD", "HEAD"),
            ("head", "head"),
            ("origin/head", "head"),
            ("upstream/HEAD", "HEAD"),
            ("upstream/head", "head"),
        ];
        for (i, (typed, name)) in rows.into_iter().enumerate() {
            match crate::worktree::create_worktree_from_branch(
                clone.to_str().unwrap(),
                "repo",
                &format!("ws{i}"),
                &tmp.path().join("state"),
                typed,
            ) {
                crate::worktree::WorktreeResult::Fallback { reason } => assert_eq!(
                    reason,
                    format!(
                        "refusing branch {name}: on a case-insensitive filesystem it is the \
                         remote's HEAD (its default-branch pointer)"
                    )
                ),
                crate::worktree::WorktreeResult::Created { branch_name, .. } => {
                    panic!("{typed}: checked out {branch_name}")
                }
            }
        }
    }

    #[test]
    fn ensure_branch_fetched_refuses_a_subdirectory_of_a_repo() {
        // A subdir would otherwise resolve, and fetch, in the repo above it.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let sub = tmp.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let not_a_repo = TempDir::new().unwrap();
        for dir in [sub.as_path(), not_a_repo.path()] {
            let dir = dir.to_str().unwrap();
            assert!(!needs_fetch(dir, "main"), "{dir}");
            let err = ensure_branch_fetched(dir, "main").unwrap_err();
            assert!(err.contains("is not a git repository"), "{err}");
        }
    }

    #[test]
    fn only_a_name_unlike_head_is_fetchable_from_origin() {
        let cases = [
            ("main", true),
            ("HEADer", true),
            ("a.b/c.d", true),
            ("x.lockfile", true),
            ("HEAD", false),
            ("head", false),
            ("Head", false),
            // Components git refuses: these would fail the refspec raw.
            (".hidden", false),
            ("a/.b", false),
            ("foo.lock", false),
            ("a.lock/b", false),
        ];
        for (input, want) in cases {
            assert_eq!(is_origin_fetchable(input), want, "{input:?}");
        }
    }

    #[test]
    fn ensure_branch_fetched_refuses_a_branch_named_head() {
        // On a case-insensitive filesystem fetching `head` writes through the
        // `origin/HEAD` symref and moves `origin/main`. The alias makes the same
        // true on any filesystem.
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        // Its own commit, so a write through the alias would show.
        git(&origin, &["checkout", "-q", "-b", "head"]);
        std::fs::write(origin.join("h.txt"), "h").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "head"]);
        git(&origin, &["checkout", "-q", "main"]);
        git(&clone, &["symbolic-ref", "refs/remotes/origin/head", "refs/remotes/origin/main"]);
        let main = rev_parse(&clone, "refs/remotes/origin/main");
        let dir = clone.to_str().unwrap();
        let refusal = "refusing branch head: on a case-insensitive filesystem it is the remote's \
                       HEAD (its default-branch pointer)";
        assert_eq!(ensure_branch_fetched(dir, "head").unwrap_err(), refusal);
        // The issue path's fetch refuses it too, before running git.
        assert_eq!(fetch_origin_branch(dir, "head", "gh", None).unwrap_err(), refusal);
        assert_eq!(rev_parse(&clone, "refs/remotes/origin/main"), main);
    }

    #[test]
    fn ensure_branch_fetched_is_offline_for_a_local_hit() {
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        git(&origin, &["branch", "side", "HEAD"]);
        git(&clone, &["fetch", "-q", "origin"]);
        git(&clone, &["branch", "feat"]);
        git(&clone, &["update-ref", "refs/remotes/origin/only", "HEAD"]);
        // Any fetch now fails, so an Ok below proves none ran. Repointed, not
        // deleted: a background git process can still be writing into origin.
        let gone = tmp.path().join("gone");
        git(&clone, &["remote", "set-url", "origin", gone.to_str().unwrap()]);
        let dir = clone.to_str().unwrap();
        let base = tmp.path().join("state");
        let rows = [
            ("feat", "feat", None),
            ("origin/side", "side", Some("origin/side")),
            ("only", "only", Some("origin/only")),
        ];
        for (i, (typed, local, upstream)) in rows.into_iter().enumerate() {
            assert!(!needs_fetch(dir, typed), "{typed}");
            ensure_branch_fetched(dir, typed).unwrap();
            assert_eq!(checkout(&clone, &base, &format!("ws{i}"), typed), local);
            if let Some(up) = upstream {
                assert_eq!(upstream_of(&clone, local), up);
            }
        }
    }

    #[test]
    fn a_linked_branch_shadowed_by_a_remote_tracking_ref_is_refused() {
        // `alice/fix` is a legal branch name, but `create_worktree_from_branch`
        // resolves `refs/remotes/alice/fix` before `refs/remotes/origin/…`, so
        // adopting it would check out remote `alice`'s `fix` instead.
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        git(&origin, &["branch", "alice/fix", "HEAD"]);
        let head = rev_parse(&clone, "HEAD");
        git(&clone, &["update-ref", "refs/remotes/alice/fix", &head]);
        let gh = tmp.path().join("gh");
        gh_issue_stub(&gh, "alice/fix\thttps://github.com/o/r/tree/alice/fix\n", "");
        let err =
            issue_branch_with(clone.to_str().unwrap(), "123", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("refs/remotes/alice/fix"), "names the shadowing ref: {err}");
    }

    #[test]
    fn gh_cannot_prompt_through_its_own_git() {
        // `gh issue develop` runs its own `git fetch`; an encrypted ssh key that
        // isn't in the agent would otherwise block on /dev/tty, pinning a TUI
        // worker thread past the timeout.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let gh = tmp.path().join("gh");
        write_stub(
            &gh,
            "#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s\\n' \"${GIT_TERMINAL_PROMPT-UNSET}\" \
             \"${GIT_ASKPASS-UNSET}\" \"${GIT_SSH_COMMAND-UNSET}\" \
             \"${GIT_HTTP_LOW_SPEED_LIMIT-UNSET}\" \"${GIT_HTTP_LOW_SPEED_TIME-UNSET}\" \
             \"${GCM_INTERACTIVE-UNSET}\" > \"$0.env\"\nexit 1\n",
        );
        let dir = tmp.path().to_str().unwrap();
        let _ = issue_branch_with(dir, "123", gh.to_str().unwrap());
        let env = std::fs::read_to_string(format!("{}.env", gh.display())).unwrap();
        let fields: Vec<&str> = env.trim_end().split('|').collect();
        let [prompt, askpass, ssh, limit, time, gcm] = fields[..] else { panic!("{env}") };
        assert_eq!(prompt, "0", "git can't fall back to a terminal prompt");
        assert_eq!(askpass, "", "nor to an askpass helper");
        assert_eq!(gcm, "never", "nor to Git Credential Manager's own prompt");
        assert!(ssh.ends_with(SSH_OPTS), "ssh can't prompt, and gives up on a stall: {ssh}");
        // Whatever kommand0 sets (only what the user didn't) reaches gh's git.
        for (var, value) in http_stall(dir) {
            let seen = if var.ends_with("LIMIT") { limit } else { time };
            assert_eq!(seen, value, "{var}: nor can a stalled https transfer hang on");
        }
    }

    #[test]
    fn issue_branch_aborts_when_the_lookup_fails() {
        // A PR number (or an unauthenticated gh) must never reach the create
        // call, which would perform a remote write.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let gh = tmp.path().join("gh");
        write_stub(
            &gh,
            &format!(
                "#!/bin/sh\n{GH_ARGS_LINE}printf 'GraphQL: Could not resolve to an Issue with the number of 118.\\n' >&2\nexit 1\n"
            ),
        );
        let dir = tmp.path().to_str().unwrap();
        let err = issue_branch_with(dir, "118", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("Could not resolve to an Issue"), "{err}");
        assert_eq!(gh_args(&gh).len(), 1, "the create call is never reached");
    }

    #[test]
    fn issue_branch_surfaces_a_failed_create() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let gh = tmp.path().join("gh");
        write_stub(
            &gh,
            &format!(
                "#!/bin/sh\n{GH_ARGS_LINE}case \"$*\" in\n  *--list*) exit 0 ;;\n  *) printf 'remote: Permission to o/r.git denied\\n' >&2; exit 1 ;;\nesac\n"
            ),
        );
        let dir = tmp.path().to_str().unwrap();
        let err = issue_branch_with(dir, "123", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("Permission to o/r.git denied"), "gh's own message surfaces: {err}");
    }

    #[test]
    fn issue_branch_refuses_when_several_branches_are_linked() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let gh = tmp.path().join("gh");
        gh_issue_stub(
            &gh,
            "118-a\thttps://github.com/o/r/tree/118-a\n118-b\thttps://github.com/o/r/tree/118-b\n",
            "",
        );
        let dir = tmp.path().to_str().unwrap();
        let err = issue_branch_with(dir, "118", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("2 linked branches"), "{err}");
        assert!(err.contains("118-a") && err.contains("118-b"), "names the candidates: {err}");
        assert_eq!(gh_args(&gh).len(), 1, "no create call, no extra lookup");
    }

    #[test]
    fn issue_branch_reports_a_missing_gh() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let dir = tmp.path().to_str().unwrap();
        let err = issue_branch_with(dir, "123", "/nonexistent/definitely/not/gh").unwrap_err();
        assert!(err.contains("gh CLI not found"), "{err}");
    }

    #[test]
    fn a_linked_branch_is_matched_against_the_pinned_repo() {
        // A linked branch can live somewhere else (`gh issue develop
        // --branch-repo`, and GitHub's Development panel offers a repo
        // picker). `--list` reports only the NAME, so without the URL check we
        // would fetch that name from origin and silently adopt origin's
        // unrelated branch of the same name.
        //
        // `.invalid` is reserved (RFC 2606), so the accept rows fail fast at
        // DNS instead of reaching github.com with the developer's credentials.
        // Getting as far as `couldn't fetch` IS the accept assertion: it proves
        // control flow went past the check.
        let rows: &[(&str, &str)] = &[
            ("fix\thttps://github.invalid/fork/r/tree/fix\n", "lives in github.invalid/fork/r"),
            // Same repo, different case: must pass.
            ("fix\thttps://GitHub.invalid/O/R/tree/fix\n", "couldn't fetch"),
            // No URL to read: gh changing its output shape must degrade to the
            // old behaviour, not refuse every lookup.
            ("fix\n", "couldn't fetch"),
        ];
        for (row, want) in rows {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            git(&repo, &["remote", "add", "origin", "https://github.invalid/o/r.git"]);
            let gh = tmp.path().join("gh");
            gh_issue_stub(&gh, row, "");
            let err =
                issue_branch_with(repo.to_str().unwrap(), "7", gh.to_str().unwrap()).unwrap_err();
            assert!(err.contains(want), "{row:?}: expected {want:?}, got: {err}");
            if !want.starts_with("lives in") {
                assert!(!err.contains("lives in"), "{row:?}: must not be refused: {err}");
            } else {
                assert!(err.contains("not github.invalid/o/r"), "names the pin: {err}");
            }
        }
    }

    #[test]
    fn gh_unavailable_distinguishes_a_timeout_from_a_missing_binary() {
        use std::io::{Error, ErrorKind};
        let timed_out = gh_unavailable(&Error::new(ErrorKind::TimedOut, "x"));
        assert!(timed_out.contains("timed out"), "{timed_out}");
        let missing = gh_unavailable(&Error::from(ErrorKind::NotFound));
        assert!(missing.contains("gh CLI not found"), "{missing}");
        // Anything else must NOT tell the user to install the gh they have.
        let denied = gh_unavailable(&Error::from(ErrorKind::PermissionDenied));
        assert!(denied.contains("couldn't run gh"), "{denied}");
        assert!(!denied.contains("not found"), "no bogus install hint: {denied}");
    }

    #[test]
    fn batch_mode_is_appended_to_the_command_git_itself_would_use() {
        // git's own precedence: GIT_SSH_COMMAND beats core.sshCommand (see
        // git-config(1)). Reading only the environment would swap a repo-scoped
        // identity for the default key, and on the issue path that failure
        // lands AFTER the branch has been created on origin. Tabled against the
        // pure rule: reading the real environment here would switch the test
        // off for anyone who exports GIT_SSH_COMMAND, and `set_var` is
        // process-global and unsafe.
        let opts = |command: &str| format!("{command} {SSH_OPTS}");
        // (GIT_SSH_COMMAND, core.sshCommand, GIT_SSH, ssh.variant, the command)
        type Opt = Option<&'static str>;
        type Row = (Opt, Opt, Opt, Opt, String);
        let rows: &[Row] = &[
            (None, None, None, None, opts("ssh")),
            (None, Some("ssh -i /k/cfg"), None, None, opts("ssh -i /k/cfg")),
            (Some("ssh -i /k/env"), None, None, None, opts("ssh -i /k/env")),
            // The environment wins, exactly as it does for git itself.
            (Some("ssh -i /k/env"), Some("ssh -i /k/cfg"), None, None, opts("ssh -i /k/env")),
            // Blank reads as absent, so the config still gets its turn.
            (Some("   "), Some("ssh -i /k/cfg"), None, None, opts("ssh -i /k/cfg")),
            // ssh takes the FIRST value of a repeated option, so someone who
            // asked to be prompted keeps that.
            (Some("ssh -oBatchMode=no"), None, None, None, opts("ssh -oBatchMode=no")),
            // GIT_SSH ranks below both, isn't shadowed by ours, and is one word.
            (None, None, Some("/opt/my tools/ssh"), None, opts("'/opt/my tools/ssh'")),
            (None, Some("ssh -i /k/cfg"), Some("/opt/wrap"), None, opts("ssh -i /k/cfg")),
            // No OpenSSH options for what isn't OpenSSH, by name, quoted or not.
            (None, Some("plink -batch"), None, None, "plink -batch".into()),
            (None, None, Some("/opt/My Tools/PLINK.exe"), None, "'/opt/My Tools/PLINK.exe'".into()),
            (None, Some("\"/opt/PuTTY/plink\" -batch"), None, None, "\"/opt/PuTTY/plink\" -batch".into()),
            (None, Some("'/opt/plink tools/ssh' -v"), None, None, opts("'/opt/plink tools/ssh' -v")),
            (None, Some("\"/opt/My Tools\"/plink -v"), None, None, "\"/opt/My Tools\"/plink -v".into()),
            (None, Some("/opt/My\\ Tools/plink -v"), None, None, "/opt/My\\ Tools/plink -v".into()),
            (None, Some("\"/opt/plink\"/ssh"), None, None, opts("\"/opt/plink\"/ssh")),
            // Or by variant; a value git doesn't know means ssh, as for git.
            (None, Some("ssh"), None, Some("simple"), "ssh".into()),
            (None, Some("wrap"), None, Some("putty"), "wrap".into()),
            (None, Some("wrap"), None, Some("plink"), "wrap".into()),
            (None, Some("wrap"), None, Some("tortoiseplink"), "wrap".into()),
            (None, Some("plink"), None, Some(""), opts("plink")),
            (None, Some("wrap"), None, Some("ssh"), opts("wrap")),
            (None, Some("wrap"), None, Some("OpenSSH"), opts("wrap")),
            (None, Some("wrap"), None, Some("auto"), opts("wrap")),
        ];
        for (env, cfg, program, variant, want) in rows {
            let got = ssh_command_with_batch_mode(*env, *cfg, *program, *variant);
            assert_eq!(&got, want, "{env:?} / {cfg:?} / {program:?} / {variant:?}");
        }

        // The repo-backed half, which does not depend on the environment.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let dir = tmp.path().to_str().unwrap();
        assert_eq!(git_config_value(dir, "core.sshCommand"), None, "unset reads as None");
        git(tmp.path(), &["config", "core.sshCommand", "ssh -i /k/id"]);
        assert_eq!(git_config_value(dir, "core.sshCommand"), Some("ssh -i /k/id".to_string()));
    }

    #[test]
    fn wait_bounded_in_gives_up_but_leaves_the_child_to_finish() {
        // Abandoned, never killed: a slow fetch still lands its ref.
        let tmp = TempDir::new().unwrap();
        let marker = tmp.path().join("finished");
        let child = Command::new("sh")
            .args(["-c", &format!("sleep 0.3; touch '{}'", marker.display())])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let err = wait_bounded_in(child, std::time::Duration::from_millis(50)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(marker.exists(), "the child ran on past the deadline");
    }

    #[test]
    fn the_https_stall_limit_yields_to_the_users_own() {
        // The rule: kommand0's value for each variable the user didn't set.
        let (limit, time) = (("GIT_HTTP_LOW_SPEED_LIMIT", "1"), ("GIT_HTTP_LOW_SPEED_TIME", "300"));
        assert_eq!(stall_env(false, false), [limit, time]);
        assert_eq!(stall_env(true, false), [time]);
        assert_eq!(stall_env(false, true), [limit]);
        assert_eq!(stall_env(true, true), []);
        // And a URL-scoped key counts as set (the environment half is
        // process-global, so it isn't set here).
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let dir = tmp.path().to_str().unwrap();
        let limit_is_ours = http_stall(dir).contains(&limit);
        git(tmp.path(), &["config", "http.https://example.com/.lowSpeedTime", "600"]);
        let stall = http_stall(dir);
        assert!(!stall.iter().any(|(var, _)| var.ends_with("TIME")), "{stall:?}");
        assert_eq!(stall.contains(&limit), limit_is_ours, "the other half is unaffected");
    }

    #[test]
    fn the_origin_fetch_updates_only_its_own_ref() {
        // A configured `remote.origin.fetch` into `refs/heads/` would otherwise
        // force-update that local branch too (git's opportunistic refmap).
        let tmp = TempDir::new().unwrap();
        let (origin, clone) = issue_fixture(tmp.path());
        git(&clone, &["branch", "wip"]);
        let wip = rev_parse(&clone, "refs/heads/wip");
        git(&clone, &["config", "--add", "remote.origin.fetch", "+refs/heads/main:refs/heads/wip"]);
        std::fs::write(origin.join("b.txt"), "b").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "b"]);
        fetch_origin_branch(clone.to_str().unwrap(), "main", "gh", None).unwrap();
        assert_eq!(rev_parse(&clone, "refs/remotes/origin/main"), rev_parse(&origin, "main"));
        assert_eq!(rev_parse(&clone, "refs/heads/wip"), wip, "the local branch stays put");
    }

    #[test]
    fn issue_branch_errors_when_the_fetch_fails() {
        // No origin to fetch from: returning Ok here would hand out a branch
        // that isn't in the repo at all.
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let gh = tmp.path().join("gh");
        gh_issue_stub(&gh, "123-linked\thttps://github.com/o/r/tree/123-linked\n", "");
        let dir = tmp.path().to_str().unwrap();
        let err = issue_branch_with(dir, "123", gh.to_str().unwrap()).unwrap_err();
        assert!(err.contains("couldn't fetch"), "{err}");
    }
}
