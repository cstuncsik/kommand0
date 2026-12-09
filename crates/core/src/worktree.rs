use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// Result of attempting to create a git worktree.
pub enum WorktreeResult {
    /// Worktree was created successfully.
    Created {
        worktree_path: String,
        branch_name: String,
        /// The post-checkout hook's last stderr line when it failed, or "the
        /// hook printed nothing" (the worktree is still made).
        hook_error: Option<String>,
    },
    /// Worktree creation failed; caller should fall back to repo root.
    Fallback {
        reason: String,
    },
}

/// Check if a path is a git repository.
pub(crate) fn is_git_repo(repo_path: &str) -> bool {
    Path::new(repo_path).join(".git").exists()
}

/// Whether a fully-qualified ref (e.g. `refs/heads/foo`, `refs/remotes/origin/foo`)
/// exists in the repo. Uses `show-ref --verify` (exact ref lookup), not
/// `rev-parse` (which applies revision syntax, so e.g. `main^{commit}` would
/// false-positively resolve).
pub(crate) fn verify_ref(repo_path: &str, full_ref: &str) -> bool {
    Command::new("git")
        .args(["-C", repo_path, "show-ref", "--verify", "--quiet", full_ref])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// True if a branch named exactly `name` exists locally (`refs/heads/<name>`) or
/// on origin (`refs/remotes/origin/<name>`). Exact-name lookup — a legacy
/// `kommand0/<name>` branch does NOT count — via `git show-ref --verify`, so
/// revision syntax like `main^{commit}` never matches. Both the "branch exists →
/// checkout or fork?" offer and [`unique_branch_name`] use THIS check, so
/// detection and minting agree on what "exists" means (an origin-only branch
/// must suffix the fork, or we'd mint a bare local branch shadowing a divergent
/// `origin/<name>`).
pub fn branch_exists_bare(repo_path: &str, name: &str) -> bool {
    // "HEAD" (in any case: `head` aliases it on a case-insensitive filesystem)
    // is never a branch: `refs/remotes/origin/HEAD` is a symbolic pointer to
    // the default branch, so treat it as no match rather than a false positive.
    if crate::git::is_head_alias(name) {
        return false;
    }
    verify_ref(repo_path, &format!("refs/heads/{name}"))
        || verify_ref(repo_path, &format!("refs/remotes/origin/{name}"))
}

/// `<base_dir>/worktrees/<repo_id>/<workspace_name>` as an absolute path.
/// `Err(reason)` if the repo id is unsafe as a path segment or the parent is a
/// checked-out worktree.
///
/// Coexistence invariant: `worktrees/` may contain legacy flat `<name>` dirs
/// (pre-nesting layout) alongside `<repo-id>/` dirs. Paths are read from
/// state, never re-derived from names; never sweep `worktrees/` by pattern.
pub(crate) fn worktree_dir(
    repo_id: &str,
    workspace_name: &str,
    base_dir: &Path,
) -> std::result::Result<PathBuf, String> {
    // state.json is hand-editable: the id must be exactly one normal path
    // segment (rejects `.`/`..`, separators, and a Windows drive prefix like
    // `C:x`, any of which would make `join` escape `worktrees/`). A leading
    // dash could trip git arg parsing, and a backslash is refused even where
    // it is a plain segment char (mirrors `validate_new_workspace_name`).
    let mut comps = Path::new(repo_id).components();
    let one_normal = matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none();
    if repo_id.trim().is_empty()
        || repo_id.starts_with('-')
        || repo_id.contains('\\')
        || !one_normal
    {
        return Err(format!("invalid repo id for worktree dir: {repo_id:?}"));
    }
    let parent = base_dir.join("worktrees").join(repo_id);
    // A legacy flat WORKTREE that happens to be named like this repo's id:
    // nesting inside a checked-out tree would let that legacy workspace's
    // later deletion recursively remove the nested worktrees. Refuse instead.
    if parent.join(".git").exists() {
        return Err(format!("parent dir is a checked-out worktree: {}", parent.display()));
    }
    let worktree_dir = parent.join(workspace_name);
    // The worktree dir doesn't exist yet; make the path absolute so git is happy.
    Ok(if worktree_dir.is_relative() {
        std::env::current_dir().unwrap_or_default().join(&worktree_dir)
    } else {
        worktree_dir
    })
}

/// [`worktree_dir`] as a string, clearing a stale worktree already there.
/// `Err(reason)` if the dir can't be built or a dir still blocks the path.
fn prepare_worktree_dir(
    repo_path: &str,
    repo_id: &str,
    workspace_name: &str,
    base_dir: &Path,
) -> std::result::Result<String, String> {
    let worktree_dir = worktree_dir(repo_id, workspace_name, base_dir)?;
    let worktree_path = worktree_dir.to_string_lossy().to_string();

    if worktree_dir.exists() {
        let _ = Command::new("git")
            .args(["-C", repo_path, "worktree", "remove", &worktree_path, "--force"])
            .output();
        if worktree_dir.exists() {
            return Err(format!("worktree path already exists: {worktree_path}"));
        }
    }
    Ok(worktree_path)
}

/// Find a unique branch name by appending -2, -3, etc. Uniqueness is checked
/// against local AND origin refs (`branch_exists_bare`), so a fork after the
/// checkout offer always suffixes rather than shadowing the existing branch.
fn unique_branch_name(repo_path: &str, base: &str) -> String {
    if !branch_exists_bare(repo_path, base) {
        return base.to_string();
    }
    for i in 2..100 {
        let name = format!("{base}-{i}");
        if !branch_exists_bare(repo_path, &name) {
            return name;
        }
    }
    // Fallback with timestamp
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{base}-{ts}")
}

/// `s` with its accents stripped (NFD, then drop the combining marks):
/// `ajándék` becomes `ajandek`. Every branch kommand0 names goes through this
/// (a forked workspace branch here, an issue's linked branch in
/// [`crate::git::issue_branch`]): GitHub flags a non-ASCII head ref on every PR
/// as "may contain hidden characters" and escapes it (`aj\u00e1nd\u00e9k`) in
/// the links. Letters that are not a base + mark (`ø`, `ł`, `ß`) pass through
/// unchanged.
pub(crate) fn strip_accents(s: &str) -> String {
    s.nfd().filter(|c| !is_combining_mark(*c)).collect()
}

/// Create a git worktree for a workspace.
///
/// The worktree is placed at `<base_dir>/worktrees/<repo_id>/<workspace_name>`.
/// A new branch named after the workspace, accents stripped ([`strip_accents`];
/// the workspace and its worktree dir keep the name as typed), is created
/// (suffixed `-2`, `-3`, … when a branch of that name already exists locally or
/// on origin).
///
/// Returns `WorktreeResult::Fallback` if the repo is not a git repo or
/// if worktree creation fails for any reason.
pub fn create_worktree(
    repo_path: &str,
    repo_id: &str,
    workspace_name: &str,
    base_dir: &Path,
) -> WorktreeResult {
    // Validate git repo
    if !is_git_repo(repo_path) {
        return WorktreeResult::Fallback {
            reason: format!("{repo_path} is not a git repository"),
        };
    }

    let worktree_path = match prepare_worktree_dir(repo_path, repo_id, workspace_name, base_dir) {
        Ok(p) => p,
        Err(reason) => return WorktreeResult::Fallback { reason },
    };

    // Find a unique branch name
    let branch = unique_branch_name(repo_path, &strip_accents(workspace_name));

    // Create the worktree on a fresh branch.
    let output = git_no_prompt(repo_path)
        .args(["worktree", "add", &worktree_path, "-b", &branch])
        .output();
    finish_worktree_add(repo_path, output, worktree_path, branch)
}

/// `git -C <repo_path>` for a `worktree add` that can't prompt: a hook or an
/// LFS smudge reaching the network would otherwise ask on the terminal, reading
/// keys meant for the TUI. The rest of [`crate::git::fetch_origin_branch`]'s
/// recipe is left out: its 20 s `wait_bounded` cap would abandon a big healthy
/// checkout, and its gc flags only matter for a fetch.
fn git_no_prompt(repo_path: &str) -> Command {
    let mut git = Command::new("git");
    git.args(["-C", repo_path])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_SSH_COMMAND", crate::git::batch_ssh_command(repo_path))
        .envs(crate::git::http_stall(repo_path));
    git
}

/// Map the `git worktree add` result to a [`WorktreeResult`], copying the repo's
/// `.worktree-copy` files into a freshly-created worktree. A failed add that
/// left its own worktree (a failed post-checkout hook) counts as created.
///
/// `repo_path` is the source repo root (where `.worktree-copy` lives). The copy
/// runs only on the success arm — a `Fallback` worktree never exists to copy
/// into — and is best-effort: a copy failure is logged, not propagated, so it
/// can't turn a `Created` worktree into a `Fallback`.
fn finish_worktree_add(
    repo_path: &str,
    output: std::io::Result<std::process::Output>,
    worktree_path: String,
    branch_name: String,
) -> WorktreeResult {
    match output {
        Ok(result) if result.status.success() => {
            copy_worktree_files(repo_path, &worktree_path);
            WorktreeResult::Created { worktree_path, branch_name, hook_error: None }
        }
        // git keeps a worktree whose post-checkout hook failed, and removes
        // one it gave up on; the dir didn't exist before the add.
        Ok(result) if made_by_this_add(repo_path, &worktree_path, &branch_name) => {
            let stderr = String::from_utf8_lossy(&result.stderr);
            tracing::warn!(
                worktree = worktree_path,
                "git worktree add failed but kept the worktree: {}",
                stderr.trim()
            );
            copy_worktree_files(repo_path, &worktree_path);
            // The hook's last line, past what git prints around the checkout.
            let git_own = ["Preparing worktree", "HEAD is now at", "Updating files"];
            let hook_line = stderr
                .lines()
                .map(str::trim)
                .rev()
                .find(|l| !l.is_empty() && !git_own.iter().any(|p| l.starts_with(p)));
            let hook_error = Some(hook_line.unwrap_or("the hook printed nothing").to_string());
            WorktreeResult::Created { worktree_path, branch_name, hook_error }
        }
        Ok(result) => {
            let stderr = String::from_utf8_lossy(&result.stderr);
            WorktreeResult::Fallback {
                reason: format!("git worktree add failed: {}", stderr.trim()),
            }
        }
        Err(e) => WorktreeResult::Fallback { reason: format!("failed to run git: {e}") },
    }
}

/// Whether the worktree at `worktree_path` is the one a failed add of `branch`
/// made: this repo's, on `branch`, and unlocked. A concurrent create or another
/// repository can fill the path too, and an add still running, or killed, holds
/// the lock.
fn made_by_this_add(repo_path: &str, worktree_path: &str, branch: &str) -> bool {
    let admin = || {
        crate::cleanup::check_git_stdout(worktree_path, &["rev-parse", "--absolute-git-dir"], &[])
    };
    Path::new(worktree_path).join(".git").exists()
        && crate::cleanup::worktree_head(repo_path, worktree_path, branch).as_deref() == Ok(branch)
        && admin().is_some_and(|dir| !Path::new(&dir).join("locked").exists())
}

/// Copy the repo's configured files into a freshly-created worktree, mirroring
/// the user's `wt` shell helper.
///
/// The manifest is `<repo>/.worktree-copy`: one glob pattern per line (relative
/// to the repo root), with blank lines and `#` comments ignored. Every match is
/// copied into the worktree preserving its path relative to the root. When the
/// manifest is **absent** the patterns fall back to `[".env*"]` (the common case
/// of carrying local env files across worktrees); a **present-but-empty**
/// manifest (all blank/comment lines) is an explicit "copy nothing" and does NOT
/// fall back, and a present-but-unreadable one copies nothing (no surprise env
/// copy on a permission/UTF-8 error).
///
/// Best-effort throughout: every failure is `tracing::warn!`-logged (never
/// stdout — that would corrupt the TUI's alt-screen) and skipped. The worktree
/// already exists, so a copy error must not be fatal.
fn copy_worktree_files(repo_path: &str, worktree_path: &str) {
    let root = Path::new(repo_path);
    let dest_root = Path::new(worktree_path);

    // Fallback fires only when the manifest is ABSENT. A present-but-empty file
    // means "copy nothing"; a present-but-unreadable one (permissions, non-UTF-8)
    // also copies nothing rather than silently falling back to `.env*`.
    let patterns: Vec<String> = match std::fs::read_to_string(root.join(".worktree-copy")) {
        Ok(contents) => contents
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(String::from)
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![".env*".to_string()],
        Err(e) => {
            tracing::warn!("worktree-copy: cannot read .worktree-copy ({e}); copying nothing");
            return;
        }
    };

    for pattern in &patterns {
        copy_pattern(root, dest_root, pattern);
    }
}

/// Expand one glob `pattern` (relative to `root`) and copy each match into
/// `dest_root`, preserving the match's path relative to `root`.
///
/// Anchoring: the pattern is glued to `root` by string concatenation (not
/// `Path::join`, which would discard an absolute pattern), with `root` escaped so
/// glob metacharacters in the repo path itself (`[`, `*`) are treated literally;
/// `glob` would otherwise walk from the process cwd.
///
/// Matching mirrors zsh: **case-sensitive** (unlike `MatchOptions::default()`),
/// and `require_literal_leading_dot` is gated per pattern off its FINAL component
/// so `.env*` matches dotfiles while a bare `*` (or `src/**/*.rs`) does not. The
/// gate keys on the last segment only; exotic patterns mixing dot and non-dot
/// directory segments (e.g. `*/.env*`) may differ slightly from zsh.
///
/// Escapes are blocked on both sides: a match whose relative path has a `..`/root
/// component, or whose real (canonicalized) path leaves `root`, is skipped —
/// `glob` follows symlinked directories, so `link/secret` can resolve outside the
/// repo with a clean-looking `rel`. A destination that would be written through a
/// pre-existing symlink in the worktree is also skipped. All failures are warned
/// and skipped.
fn copy_pattern(root: &Path, dest_root: &Path, pattern: &str) {
    let pat = format!("{}/{}", glob::Pattern::escape(&root.to_string_lossy()), pattern);
    // zsh matches dotfiles only when the final component leads with a literal `.`.
    let final_dot = pattern.rsplit('/').next().is_some_and(|c| c.starts_with('.'));
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: false,
        require_literal_leading_dot: !final_dot,
    };
    let entries = match glob::glob_with(&pat, options) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(pattern, "bad worktree-copy glob pattern: {e}");
            return;
        }
    };
    // Real repo root, to confirm each match stays inside it once symlinks resolve.
    let canon_root = match root.canonicalize() {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("worktree-copy: cannot canonicalize repo root: {e}");
            return;
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!("worktree-copy glob walk error: {e}");
                continue;
            }
        };
        let Ok(rel) = entry.strip_prefix(root) else {
            tracing::warn!(entry = %entry.display(), "worktree-copy match outside repo root; skipping");
            continue;
        };
        // Source guard: cheap `..`/root reject (strip_prefix doesn't normalize),
        // then a canonical-containment check, since `glob` follows symlinked dirs.
        if rel.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir)) {
            tracing::warn!(rel = %rel.display(), "worktree-copy path escapes worktree; skipping");
            continue;
        }
        match entry.canonicalize() {
            Ok(real) if real.starts_with(&canon_root) => {}
            _ => {
                tracing::warn!(entry = %entry.display(), "worktree-copy match resolves outside repo (symlink?); skipping");
                continue;
            }
        }

        let dest = dest_root.join(rel);
        // Dest guard: don't write THROUGH a pre-existing symlink in the worktree
        // (a committed symlink could redirect the write outside it).
        if !dest_path_is_safe(dest_root, rel) {
            tracing::warn!(dest = %dest.display(), "worktree-copy dest crosses a symlink; skipping");
            continue;
        }
        if let Some(parent) = dest.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            tracing::warn!(dest = %dest.display(), "worktree-copy mkdir failed: {e}");
            continue;
        }
        if let Err(e) = copy_recursive(&entry, &dest) {
            tracing::warn!(src = %entry.display(), dest = %dest.display(), "worktree-copy failed: {e}");
        }
    }
}

/// True if no already-existing ancestor of `rel` under `dest_root` is a symlink —
/// i.e. writing `dest_root/rel` won't follow a link out of the worktree. Missing
/// components are fine (created later as real dirs); only an existing symlink
/// component is unsafe.
fn dest_path_is_safe(dest_root: &Path, rel: &Path) -> bool {
    let mut p = dest_root.to_path_buf();
    for comp in rel.components() {
        p.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&p)
            && meta.file_type().is_symlink()
        {
            return false;
        }
    }
    true
}

/// Recursively copy `src` to `dest`, mirroring `cp -r`.
///
/// A directory is created and its entries copied recursively; a regular file is
/// copied with [`std::fs::copy`]. A symlink encountered during the walk is
/// skipped (logged) — unlike `cp -r` we don't follow it, avoiding cycles and
/// stray link targets. A small, deliberate divergence from `cp -r`. (Matches that
/// escape the repo via a symlinked component are already rejected in
/// `copy_pattern`; this skip covers symlinks found while recursing a copied dir.)
fn copy_recursive(src: &Path, dest: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        tracing::warn!(src = %src.display(), "worktree-copy skipping symlink");
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dest)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dest.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dest).map(|_| ())
    }
}

/// How `create_worktree_from_branch` checks a branch ref out.
enum BranchRef {
    /// An existing local branch, checked out as-is.
    Local(String),
    /// A remote-tracking ref: a new local branch `local` tracking `upstream`.
    Track { local: String, upstream: String },
}

/// Resolve `branch_ref` from local refs alone (no network), in order:
/// `refs/heads/<r>`, `refs/remotes/<r>` (local = `r` minus its first segment),
/// `refs/remotes/origin/<r>`. A tracking ref whose local name is `HEAD` in any
/// case is no branch: it resolves through the remote's HEAD symref (see
/// [`crate::git::is_head_alias`]). Only that rule applies here: a ref git
/// already holds checks out under git's own naming rules, and the stricter
/// fetch rules ([`crate::git::is_origin_fetchable`]) are for names that
/// reach a refspec. `Err` is the user-facing reason.
fn resolve_branch_ref(repo_path: &str, branch_ref: &str) -> Result<BranchRef, String> {
    let not_found = || format!("branch not found: {branch_ref}");
    // git creates a branch `@`, but it is rev-parse shorthand for HEAD and
    // cleanup refuses to delete it, so it is never checked out, local or not.
    let bare = branch_ref.strip_prefix("origin/").unwrap_or(branch_ref);
    if bare == "@" {
        return Err(not_found());
    }
    if verify_ref(repo_path, &format!("refs/heads/{branch_ref}")) {
        return Ok(BranchRef::Local(branch_ref.to_string()));
    }
    // A `head` typed with or without `origin/` is refused even with no alias
    // ref around, so the message doesn't depend on the filesystem.
    if let Some(refusal) = crate::git::head_alias_refusal(bare) {
        return Err(refusal);
    }
    let (local, upstream) = if verify_ref(repo_path, &format!("refs/remotes/{branch_ref}")) {
        // e.g. "origin/feat/x" -> local "feat/x"
        let local = branch_ref.split_once('/').map(|(_, r)| r).unwrap_or(branch_ref);
        (local.to_string(), branch_ref.to_string())
    } else if verify_ref(repo_path, &format!("refs/remotes/origin/{branch_ref}")) {
        (branch_ref.to_string(), format!("origin/{branch_ref}"))
    } else {
        return Err(not_found());
    };
    if let Some(refusal) = crate::git::head_alias_refusal(&local) {
        return Err(refusal);
    }
    if local == "@" {
        return Err(not_found());
    }
    Ok(BranchRef::Track { local, upstream })
}

/// Whether `create_worktree_from_branch` can check `branch_ref` out without a fetch.
pub(crate) fn branch_ref_exists(repo_path: &str, branch_ref: &str) -> bool {
    resolve_branch_ref(repo_path, branch_ref).is_ok()
}

/// Whether a configured `remote.origin.fetch` refspec already maps
/// `refs/heads/<branch>` into the local ref space. False for a `--single-branch`
/// clone asked about any other branch.
fn origin_fetches(repo_dir: &str, branch: &str) -> bool {
    let Ok(out) = Command::new("git")
        .args(["-C", repo_dir, "config", "--get-all", "remote.origin.fetch"])
        .env_remove("GIT_CONFIG")
        .output()
    else {
        return false;
    };
    let want = format!("refs/heads/{branch}");
    String::from_utf8_lossy(&out.stdout).lines().any(|spec| {
        let src = spec.trim().trim_start_matches('+').split(':').next().unwrap_or_default();
        match src.split_once('*') {
            // The length term stops `pre` and `post` overlapping in `want`:
            // without it `+refs/heads/a*a:…` claims to cover `refs/heads/a`,
            // and the widening that the branch actually needs is skipped.
            Some((pre, post)) => {
                want.len() >= pre.len() + post.len()
                    && want.starts_with(pre)
                    && want.ends_with(post)
            }
            None => src == want,
        }
    })
}

/// A `--single-branch` clone maps only its own branch, and `worktree add
/// --track` then dies with "not a branch" on any other tracking ref. Add
/// `<branch>*` to origin's refspecs unless one already covers it. A glob, so it
/// also fetches every origin branch starting with `<branch>` from then on: the
/// price of a plain `git fetch` that never breaks once origin deletes the
/// branch. Only called once the tracking ref exists, so a typo never gets here.
/// Best-effort: a failure is logged and the checkout's own error is the one
/// worth showing.
fn widen_origin_fetch(repo_dir: &str, branch: &str) {
    if !crate::git::is_origin_fetchable(branch) || origin_fetches(repo_dir, branch) {
        return;
    }
    // A glob that matches `head` (`h*`, `He*`) would fetch origin's `head`
    // branch into `refs/remotes/origin/head`, which on a case-insensitive
    // filesystem is the `origin/HEAD` file: the fetch writes through the
    // symref and moves `origin/<default>`, or plants a fake `origin/HEAD` when
    // there is none. So an exact refspec, at the price of a plain fetch failing
    // once origin deletes the branch.
    let lower = branch.to_ascii_lowercase();
    let spec = if "head".starts_with(&lower) { branch.to_string() } else { format!("{branch}*") };
    match Command::new("git")
        .args(["-C", repo_dir, "remote", "set-branches", "--add", "origin", &spec])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(st) if st.success() => {}
        Ok(st) => tracing::warn!(branch, "couldn't widen remote.origin.fetch ({st})"),
        Err(e) => tracing::warn!(branch, "couldn't widen remote.origin.fetch ({e})"),
    }
}

/// Create a worktree (at `<base_dir>/worktrees/<repo_id>/<workspace_name>`)
/// that checks out an EXISTING branch instead of forking a
/// new one. `branch_ref` may be a local branch (`feat/x`), a
/// remote-tracking ref (`origin/feat/x`), or a bare name that exists under
/// `origin/`. For a remote-only ref a local tracking branch is created; for a
/// local branch it's checked out directly (git refuses if it's already checked
/// out in another worktree — surfaced as a `Fallback`).
///
/// Local refs only: callers run [`crate::git::ensure_branch_fetched`] first for
/// a branch that may exist only on origin.
pub fn create_worktree_from_branch(
    repo_path: &str,
    repo_id: &str,
    workspace_name: &str,
    base_dir: &Path,
    branch_ref: &str,
) -> WorktreeResult {
    if !is_git_repo(repo_path) {
        return WorktreeResult::Fallback {
            reason: format!("{repo_path} is not a git repository"),
        };
    }
    let worktree_path = match prepare_worktree_dir(repo_path, repo_id, workspace_name, base_dir) {
        Ok(p) => p,
        Err(reason) => return WorktreeResult::Fallback { reason },
    };

    // Resolve the ref: an existing local branch is checked out directly; a remote
    // ref gets a new local tracking branch (named after the remote's short name).
    let (args, branch_name): (Vec<String>, String) = match resolve_branch_ref(repo_path, branch_ref) {
        Ok(BranchRef::Local(b)) => {
            (vec!["worktree".into(), "add".into(), worktree_path.clone(), b.clone()], b)
        }
        Ok(BranchRef::Track { local, upstream }) => {
            // A leftover `refs/heads/<local>` makes the add fail "already
            // exists", so leave the config alone on a doomed create.
            if upstream == format!("origin/{local}")
                && !verify_ref(repo_path, &format!("refs/heads/{local}"))
            {
                widen_origin_fetch(repo_path, &local);
            }
            (vec!["worktree".into(), "add".into(), "--track".into(), "-b".into(),
                  local.clone(), worktree_path.clone(), upstream],
             local)
        }
        Err(reason) => return WorktreeResult::Fallback { reason },
    };

    let output = git_no_prompt(repo_path).args(&args).output();
    finish_worktree_add(repo_path, output, worktree_path, branch_name)
}

/// Best-effort rmdir of the worktree's parent (`worktrees/<repo-id>/`) once
/// its last worktree is gone. `remove_dir` (never `_all`) only deletes an
/// EMPTY dir, so a sibling worktree keeps it alive; for a legacy flat
/// worktree the parent is `worktrees/` itself, removed only when empty and
/// recreated on demand, a harmless no-op.
pub fn remove_empty_parent(worktree_path: &str) {
    if let Some(parent) = Path::new(worktree_path).parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

/// Remove a git worktree. Idempotent — returns Ok if path doesn't exist.
///
/// Uses `--force` to handle dirty worktrees (since the workspace is being deleted).
pub fn remove_worktree(repo_path: &str, worktree_path: &str) -> Result<()> {
    if !Path::new(worktree_path).exists() {
        // Common flow: the merged-workspace cleanup already removed the worktree and
        // the follow-up workspace delete lands here; still clear a now-empty
        // worktrees/<repo-id>/ parent. NOT done on the failure arms below
        // (git refusing can mean the state path never was a worktree).
        remove_empty_parent(worktree_path);
        return Ok(());
    }

    // `--` so a state-authored path can never parse as an option.
    let output = Command::new("git")
        .args([
            "-C",
            repo_path,
            "worktree",
            "remove",
            "--force",
            "--",
            worktree_path,
        ])
        .output();

    match output {
        Ok(result) if result.status.success() => {
            remove_empty_parent(worktree_path);
            Ok(())
        }
        Ok(result) => {
            let stderr = String::from_utf8_lossy(&result.stderr);
            // Log but don't fail — worktree removal shouldn't block workspace
            // deletion. `tracing` (not stderr, which would corrupt the TUI's
            // alt-screen) so it reaches the app's log file.
            tracing::warn!(
                worktree = worktree_path,
                "git worktree remove failed: {}",
                stderr.trim()
            );
            Ok(())
        }
        Err(e) => {
            tracing::warn!(worktree = worktree_path, "failed to run git worktree remove: {e}");
            Ok(())
        }
    }
}

/// `git worktree prune` in `repo_path`: clears stale `.git/worktrees/<n>`
/// entries. `Err` is git's trimmed stderr (lossy) or the spawn error, for a
/// caller that wants to warn; best-effort callers ignore it.
pub(crate) fn prune_worktrees(repo_path: &str) -> std::result::Result<(), String> {
    match Command::new("git").args(["-C", repo_path, "worktree", "prune"]).output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::fetch_specs;
    use std::process::Command;
    use tempfile::TempDir;

    fn init_git_repo(dir: &Path) {
        // Set a local identity so the commit succeeds on a runner with no global
        // git config (e.g. Linux CI); `-b main` pins the initial branch. Without
        // the commit, HEAD is unborn and branch-collision detection misbehaves.
        let git = |args: &[&str]| Command::new("git").args(args).current_dir(dir).output().unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "user.name", "t"]);
        git(&["commit", "--allow-empty", "-m", "init"]);
    }

    /// Write `contents` to `dir/rel`, creating parent dirs as needed.
    fn write_file(dir: &Path, rel: &str, contents: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn create_worktree_not_git_repo() {
        let tmp = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        let result = create_worktree(
            tmp.path().to_str().unwrap(),
            "r1",
            "test-ws",
            base.path(),
        );
        match result {
            WorktreeResult::Fallback { reason } => {
                assert!(reason.contains("not a git repository"));
            }
            WorktreeResult::Created { .. } => panic!("expected fallback"),
        }
    }

    #[test]
    fn create_and_remove_worktree() {
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());

        let result = create_worktree(
            repo.path().to_str().unwrap(),
            "r1",
            "my-feature",
            base.path(),
        );
        match result {
            WorktreeResult::Created {
                worktree_path,
                branch_name,
                ..
            } => {
                assert!(Path::new(&worktree_path).exists());
                assert_eq!(branch_name, "my-feature", "branch is named after the workspace");

                // Remove it
                remove_worktree(
                    repo.path().to_str().unwrap(),
                    &worktree_path,
                )
                .unwrap();
                assert!(!Path::new(&worktree_path).exists());
            }
            WorktreeResult::Fallback { reason } => {
                panic!("expected Created, got Fallback: {reason}");
            }
        }
    }

    #[test]
    fn remove_nonexistent_worktree_ok() {
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let result = remove_worktree(
            repo.path().to_str().unwrap(),
            "/nonexistent/path",
        );
        assert!(result.is_ok());
    }

    #[test]
    fn create_worktree_rejects_unsafe_repo_ids() {
        // state.json is hand-editable: a repo id with a path separator or
        // `..` must not let the worktree dir escape `worktrees/` (analogue of
        // create_workspace_rejects_unsafe_names for the sibling segment).
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        for bad in ["", "  ", ".", "..", "a/b", "a\\b", "-rf"] {
            match create_worktree(repo.path().to_str().unwrap(), bad, "ws", base.path()) {
                WorktreeResult::Fallback { reason } => {
                    assert!(reason.contains("invalid repo id"), "{bad:?}: {reason}");
                }
                WorktreeResult::Created { .. } => panic!("{bad:?} must be rejected"),
            }
        }
        // Nothing escaped `worktrees/` (a `..` id would land at base/ws) and
        // the rejection fired before any dir was created at all.
        assert!(!base.path().join("ws").exists(), "`..` id must not escape worktrees/");
        assert!(!base.path().join("worktrees").exists(), "no dir created for a rejected id");
    }

    #[test]
    fn create_worktree_refuses_a_flat_worktree_parent() {
        // A legacy flat worktree named exactly like this repo's id: nesting
        // inside a checked-out tree would let its later deletion recursively
        // remove the nested worktrees, so it must fall back instead.
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let flat = base.path().join("worktrees").join("r1");
        let out = Command::new("git")
            .args(["-C", rp, "worktree", "add", flat.to_str().unwrap(), "-b", "legacy"])
            .output()
            .unwrap();
        assert!(out.status.success(), "flat add: {}", String::from_utf8_lossy(&out.stderr));

        match create_worktree(rp, "r1", "ws", base.path()) {
            WorktreeResult::Fallback { reason } => {
                assert!(reason.contains("checked-out worktree"), "{reason}");
            }
            WorktreeResult::Created { .. } => panic!("must not nest inside a checked-out tree"),
        }
        assert!(flat.join(".git").exists(), "flat worktree untouched");
        assert!(!flat.join("ws").exists(), "nothing created inside it");
    }

    #[test]
    fn remove_worktree_clears_the_empty_repo_id_parent() {
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let create = |name: &str| match create_worktree(rp, "r1", name, base.path()) {
            WorktreeResult::Created { worktree_path, .. } => worktree_path,
            WorktreeResult::Fallback { reason } => panic!("expected Created, got: {reason}"),
        };
        let a = create("a");
        let b = create("b");
        let parent = base.path().join("worktrees").join("r1");

        remove_worktree(rp, &a).unwrap();
        assert!(Path::new(&b).exists(), "sibling worktree survives (rmdir, not remove_dir_all)");
        assert!(parent.exists(), "parent stays while a sibling remains");

        remove_worktree(rp, &b).unwrap();
        assert!(!parent.exists(), "empty worktrees/<repo-id>/ removed with the last worktree");
    }

    #[test]
    fn remove_worktree_already_gone_still_clears_the_empty_parent() {
        // The merged-workspace cleanup removes the worktree first; the follow-up
        // workspace delete hits remove_worktree's early return, which must
        // still clear the now-empty worktrees/<repo-id>/ dir.
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let path = match create_worktree(rp, "r1", "ws", base.path()) {
            WorktreeResult::Created { worktree_path, .. } => worktree_path,
            WorktreeResult::Fallback { reason } => panic!("expected Created, got: {reason}"),
        };
        // Remove the worktree out-of-band (as cleanup_merged_workspace does).
        Command::new("git")
            .args(["-C", rp, "worktree", "remove", &path, "--force"])
            .output()
            .unwrap();
        assert!(!Path::new(&path).exists(), "sanity: worktree gone");

        remove_worktree(rp, &path).unwrap();
        assert!(
            !base.path().join("worktrees").join("r1").exists(),
            "empty parent cleared on the early return"
        );
    }

    #[test]
    fn unique_branch_handles_collision() {
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());

        // Create first worktree
        let result1 = create_worktree(
            repo.path().to_str().unwrap(),
            "r1",
            "feature",
            base.path(),
        );
        assert!(matches!(result1, WorktreeResult::Created { .. }));

        // Create second worktree with same name but different base
        let base2 = TempDir::new().unwrap();
        let result2 = create_worktree(
            repo.path().to_str().unwrap(),
            "r1",
            "feature",
            base2.path(),
        );
        match result2 {
            WorktreeResult::Created { branch_name, .. } => {
                assert_eq!(branch_name, "feature-2", "second workspace gets a suffixed branch");
            }
            WorktreeResult::Fallback { reason } => {
                panic!("expected Created, got Fallback: {reason}");
            }
        }
    }

    #[test]
    fn unique_branch_name_suffixes_on_origin_only_branch() {
        // Pins the detection/minting agreement: the checkout offer fires on an
        // origin-only branch (branch_exists_bare checks origin refs), so the
        // fork must suffix too — a bare local `feat` would silently shadow a
        // divergent `origin/feat`.
        let origin = TempDir::new().unwrap();
        init_git_repo(origin.path());
        let op = origin.path().to_str().unwrap();
        Command::new("git").args(["-C", op, "branch", "feat"]).output().unwrap();
        let work = TempDir::new().unwrap();
        let clone = work.path().join("repo");
        Command::new("git").args(["clone", op, clone.to_str().unwrap()]).output().unwrap();
        let cp = clone.to_str().unwrap();
        // The clone has origin/feat but no local feat.
        assert!(!verify_ref(cp, "refs/heads/feat"));

        assert_eq!(unique_branch_name(cp, "feat"), "feat-2");
        assert_eq!(unique_branch_name(cp, "other"), "other", "non-colliding name stays bare");
    }

    #[test]
    fn branch_name_drops_the_workspace_names_accents() {
        // GitHub flags a non-ASCII head ref ("may contain hidden characters"),
        // so the branch is the accent-stripped name; the worktree dir keeps it.
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        match create_worktree(repo.path().to_str().unwrap(), "r1", "ajándék-tálcás-ő-ű", base.path()) {
            WorktreeResult::Created { worktree_path, branch_name, .. } => {
                assert_eq!(branch_name, "ajandek-talcas-o-u");
                assert!(
                    worktree_path.ends_with("ajándék-tálcás-ő-ű"),
                    "dir keeps the typed name: {worktree_path}"
                );
            }
            WorktreeResult::Fallback { reason } => panic!("expected Created, got Fallback: {reason}"),
        }
        assert_eq!(strip_accents("Árvíztűrő"), "Arvizturo", "case is kept");
        assert_eq!(strip_accents("plain-name"), "plain-name", "ascii is untouched");
        assert_eq!(strip_accents("øl-ß"), "øl-ß", "non-decomposable letters pass through");
    }

    #[test]
    fn from_existing_local_branch_checks_it_out() {
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        Command::new("git").args(["-C", rp, "branch", "feat"]).output().unwrap();

        match create_worktree_from_branch(rp, "r1", "ws", base.path(), "feat") {
            WorktreeResult::Created { worktree_path, branch_name, .. } => {
                assert!(Path::new(&worktree_path).exists());
                assert_eq!(branch_name, "feat", "existing branch checked out as-is (no fork)");
                let head = Command::new("git")
                    .args(["-C", &worktree_path, "rev-parse", "--abbrev-ref", "HEAD"])
                    .output()
                    .unwrap();
                assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "feat");
            }
            WorktreeResult::Fallback { reason } => panic!("expected Created, got: {reason}"),
        }
    }

    #[test]
    fn from_the_branch_the_repo_has_checked_out_is_a_fallback() {
        // git refuses before making anything, so there is nothing to adopt.
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());

        match create_worktree_from_branch(repo.path().to_str().unwrap(), "r1", "ws", base.path(), "main") {
            WorktreeResult::Fallback { reason } => assert!(reason.contains("already"), "{reason}"),
            WorktreeResult::Created { .. } => panic!("main is the repo's own checkout"),
        }
        assert!(!base.path().join("worktrees").join("r1").join("ws").exists(), "nothing at the path");
    }

    #[test]
    fn a_failed_add_adopts_only_a_worktree_it_made() {
        // The add fails on a path someone else filled: another repository on a
        // branch named like ours, a concurrent create on its own branch, an add
        // killed while it held the lock.
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let at = |name: &str| base.path().join(name).to_string_lossy().into_owned();
        let git = crate::git::tests::git;
        std::fs::create_dir(at("foreign")).unwrap();
        init_git_repo(Path::new(&at("foreign")));
        git(Path::new(&at("foreign")), &["branch", "-m", "ws"]);
        git(repo.path(), &["worktree", "add", &at("other"), "-b", "other"]);
        git(repo.path(), &["worktree", "add", &at("locked"), "-b", "ws"]);
        git(repo.path(), &["worktree", "lock", &at("locked")]);

        for name in ["foreign", "other", "locked"] {
            let output = git_no_prompt(rp).args(["worktree", "add", &at(name), "-b", "ws"]).output();
            assert!(!output.as_ref().unwrap().status.success(), "{name}: the add fails");
            match finish_worktree_add(rp, output, at(name), "ws".to_string()) {
                WorktreeResult::Fallback { .. } => {}
                WorktreeResult::Created { .. } => panic!("{name}: adopted a worktree it didn't make"),
            }
        }
    }

    #[test]
    fn branch_exists_bare_true_for_local_branch() {
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        Command::new("git").args(["-C", rp, "branch", "feat"]).output().unwrap();
        assert!(branch_exists_bare(rp, "feat"), "local branch is detected");
    }

    #[test]
    fn branch_exists_bare_true_for_origin_only_branch() {
        // An "origin" repo with a branch only present there, cloned so the clone
        // has `origin/feat` but no local `feat` (same harness as the tracking test).
        let origin = TempDir::new().unwrap();
        init_git_repo(origin.path());
        let op = origin.path().to_str().unwrap();
        Command::new("git").args(["-C", op, "branch", "feat"]).output().unwrap();
        let work = TempDir::new().unwrap();
        let clone = work.path().join("repo");
        Command::new("git").args(["clone", op, clone.to_str().unwrap()]).output().unwrap();

        assert!(
            branch_exists_bare(clone.to_str().unwrap(), "feat"),
            "an origin-only branch is detected via refs/remotes/origin/"
        );
    }

    #[test]
    fn branch_exists_bare_false_when_no_branch() {
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        assert!(!branch_exists_bare(repo.path().to_str().unwrap(), "nope"));
    }

    #[test]
    fn branch_exists_bare_ignores_kommand0_prefixed_branch() {
        // Legacy-coexistence guard: a pre-existing `kommand0/<name>` branch (from
        // versions that prefixed forks) must NOT make the BARE name match — the
        // two names are distinct branches and must not collide in detection.
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        Command::new("git").args(["-C", rp, "branch", "kommand0/feat"]).output().unwrap();
        assert!(!branch_exists_bare(rp, "feat"), "kommand0/<name> is not a bare-name match");
    }

    #[test]
    fn branch_exists_bare_false_for_head() {
        // A clone has `refs/remotes/origin/HEAD` (a symbolic default-branch
        // pointer), but "HEAD" is not a branch name — must not false-match.
        let origin = TempDir::new().unwrap();
        init_git_repo(origin.path());
        let work = TempDir::new().unwrap();
        let clone = work.path().join("repo");
        Command::new("git").args(["clone", origin.path().to_str().unwrap(), clone.to_str().unwrap()]).output().unwrap();
        assert!(!branch_exists_bare(clone.to_str().unwrap(), "HEAD"), "HEAD is not a branch");
    }

    #[test]
    fn branch_exists_bare_ignores_a_tag() {
        // A tag named `<name>` is not a branch; show-ref --verify refs/heads/<name>
        // and refs/remotes/origin/<name> both miss it.
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        Command::new("git").args(["-C", rp, "tag", "rel"]).output().unwrap();
        assert!(!branch_exists_bare(rp, "rel"), "a tag is not a branch");
    }

    #[test]
    fn branch_exists_bare_rejects_revision_syntax() {
        // Pins the show-ref (exact) vs rev-parse (revision-syntax) fix: `main^{commit}`
        // resolves under rev-parse but is not a ref name, so it must be false even
        // though `main` exists.
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        assert!(!branch_exists_bare(rp, "main^{commit}"), "revision syntax must not match");
    }

    #[test]
    fn branch_exists_bare_discriminates_among_branches() {
        // `false` in a repo that HAS other branches proves it checks the exact
        // name, not just "any branch exists".
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        Command::new("git").args(["-C", rp, "branch", "other"]).output().unwrap();
        assert!(!branch_exists_bare(rp, "feat"), "a different existing branch must not match");
    }

    #[test]
    fn from_missing_branch_is_a_fallback() {
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        match create_worktree_from_branch(repo.path().to_str().unwrap(), "r1", "ws", base.path(), "nope") {
            WorktreeResult::Fallback { reason } => assert!(reason.contains("branch not found"), "got: {reason}"),
            WorktreeResult::Created { .. } => panic!("expected Fallback for a missing branch"),
        }
    }

    #[test]
    fn from_remote_branch_creates_a_tracking_branch() {
        // An "origin" repo with a branch only present there...
        let origin = TempDir::new().unwrap();
        init_git_repo(origin.path());
        let op = origin.path().to_str().unwrap();
        Command::new("git").args(["-C", op, "branch", "feat"]).output().unwrap();
        // ...cloned, so the clone has `origin/feat` but no local `feat`.
        let work = TempDir::new().unwrap();
        let clone = work.path().join("repo");
        Command::new("git").args(["clone", op, clone.to_str().unwrap()]).output().unwrap();
        let base = TempDir::new().unwrap();

        match create_worktree_from_branch(clone.to_str().unwrap(), "r1", "ws", base.path(), "feat") {
            WorktreeResult::Created { worktree_path, branch_name, .. } => {
                assert_eq!(branch_name, "feat", "a local branch is created for the remote ref");
                let up = Command::new("git")
                    .args(["-C", &worktree_path, "rev-parse", "--abbrev-ref", "feat@{upstream}"])
                    .output()
                    .unwrap();
                assert_eq!(String::from_utf8_lossy(&up.stdout).trim(), "origin/feat", "tracks the remote");
            }
            WorktreeResult::Fallback { reason } => panic!("expected Created (tracking), got: {reason}"),
        }
    }

    /// A repo whose origin fetches only `main`, as a `--single-branch` clone does.
    fn single_branch_remote() -> TempDir {
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        Command::new("git").args(["-C", rp, "remote", "add", "-t", "main", "origin", rp]).output().unwrap();
        repo
    }

    #[test]
    fn widening_adds_one_glob_per_branch() {
        let repo = single_branch_remote();
        let rp = repo.path().to_str().unwrap();
        widen_origin_fetch(rp, "feat");
        widen_origin_fetch(rp, "feat");
        // Already covered by the `feat*` glob.
        widen_origin_fetch(rp, "feature");
        assert_eq!(
            fetch_specs(repo.path()),
            ["+refs/heads/main:refs/remotes/origin/main", "+refs/heads/feat*:refs/remotes/origin/feat*"]
        );
    }

    #[test]
    fn widening_never_adds_a_head_refspec() {
        let repo = single_branch_remote();
        let rp = repo.path().to_str().unwrap();
        widen_origin_fetch(rp, "HEAD");
        widen_origin_fetch(rp, "head");
        assert_eq!(fetch_specs(repo.path()), ["+refs/heads/main:refs/remotes/origin/main"]);
        // A glob that would match `head` gets an exact refspec instead.
        widen_origin_fetch(rp, "h");
        widen_origin_fetch(rp, "He");
        widen_origin_fetch(rp, "headx");
        assert_eq!(
            fetch_specs(repo.path()),
            [
                "+refs/heads/main:refs/remotes/origin/main",
                "+refs/heads/h:refs/remotes/origin/h",
                "+refs/heads/He:refs/remotes/origin/He",
                "+refs/heads/headx*:refs/remotes/origin/headx*",
            ]
        );
    }

    #[test]
    fn an_existing_refspec_is_never_widened_again() {
        // An exact refspec an earlier release wrote, and a glob whose prefix
        // and suffix would overlap in the branch name (`a*a` doesn't cover `a`).
        let repo = single_branch_remote();
        let rp = repo.path().to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(["-C", rp]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["config", "--add", "remote.origin.fetch", "+refs/heads/old:refs/remotes/origin/old"]);
        git(&["config", "--add", "remote.origin.fetch", "+refs/heads/a*a:refs/remotes/origin/a*a"]);
        assert!(origin_fetches(rp, "old"));
        assert!(origin_fetches(rp, "abca"));
        assert!(!origin_fetches(rp, "a"), "the overlap must not count as covered");
        let before = fetch_specs(repo.path());
        git(&["update-ref", "refs/remotes/origin/old", "HEAD"]);
        let base = TempDir::new().unwrap();
        match create_worktree_from_branch(rp, "r1", "ws", base.path(), "old") {
            WorktreeResult::Created { branch_name, .. } => assert_eq!(branch_name, "old"),
            WorktreeResult::Fallback { reason } => panic!("old must check out: {reason}"),
        }
        assert_eq!(fetch_specs(repo.path()), before, "no glob on top of the exact refspec");
    }

    #[test]
    fn a_fetched_branch_checks_out_under_gits_own_name_rules() {
        // A name git accepts but kommand0 would never fetch (a no-break
        // space): once git holds the tracking ref, it checks out as before.
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let name = "fix\u{a0}typo";
        Command::new("git").args(["-C", rp, "remote", "add", "origin", rp]).output().unwrap();
        let out = Command::new("git")
            .args(["-C", rp, "update-ref", &format!("refs/remotes/origin/{name}"), "HEAD"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(branch_ref_exists(rp, name));
        let base = TempDir::new().unwrap();
        match create_worktree_from_branch(rp, "r1", "ws", base.path(), name) {
            WorktreeResult::Created { branch_name, .. } => assert_eq!(branch_name, name),
            WorktreeResult::Fallback { reason } => panic!("must check out: {reason}"),
        }
    }

    #[test]
    fn a_typed_head_is_refused_with_no_alias_ref_around() {
        // No remote at all, so only the typed-name rule can answer: the same
        // refusal on every filesystem.
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let base = TempDir::new().unwrap();
        for typed in ["head", "origin/Head"] {
            let name = typed.strip_prefix("origin/").unwrap_or(typed);
            match create_worktree_from_branch(rp, "r1", "ws", base.path(), typed) {
                WorktreeResult::Fallback { reason } => {
                    assert_eq!(Some(reason), crate::git::head_alias_refusal(name), "{typed}")
                }
                WorktreeResult::Created { branch_name, .. } => panic!("{typed}: adopted {branch_name}"),
            }
        }
    }

    #[test]
    fn an_at_sign_branch_is_never_checked_out() {
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        Command::new("git").args(["-C", rp, "remote", "add", "origin", rp]).output().unwrap();
        Command::new("git").args(["-C", rp, "update-ref", "refs/remotes/origin/@", "HEAD"]).output().unwrap();
        Command::new("git").args(["-C", rp, "update-ref", "refs/remotes/upstream/@", "HEAD"]).output().unwrap();
        let base = TempDir::new().unwrap();
        for typed in ["@", "origin/@", "upstream/@"] {
            match create_worktree_from_branch(rp, "r1", "ws", base.path(), typed) {
                WorktreeResult::Fallback { reason } => assert_eq!(reason, format!("branch not found: {typed}")),
                WorktreeResult::Created { branch_name, .. } => panic!("{typed}: adopted {branch_name}"),
            }
        }
        // A local `@` (git creates one) is refused too: cleanup can't delete it.
        Command::new("git").args(["-C", rp, "update-ref", "refs/heads/@", "HEAD"]).output().unwrap();
        match create_worktree_from_branch(rp, "r1", "ws", base.path(), "@") {
            WorktreeResult::Fallback { reason } => assert_eq!(reason, "branch not found: @"),
            WorktreeResult::Created { .. } => panic!("checked out a local @"),
        }
    }

    #[test]
    fn a_local_branch_named_head_still_checks_out() {
        // The HEAD-alias refusal is for remote-tracking refs only.
        let repo = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let out = Command::new("git").args(["-C", rp, "branch", "head"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!crate::git::needs_fetch(rp, "head"));
        let base = TempDir::new().unwrap();
        match create_worktree_from_branch(rp, "r1", "ws", base.path(), "head") {
            WorktreeResult::Created { branch_name, .. } => assert_eq!(branch_name, "head"),
            WorktreeResult::Fallback { reason } => panic!("a local head must check out: {reason}"),
        }
    }

    #[test]
    fn a_checkout_widens_only_for_origin() {
        let repo = single_branch_remote();
        let rp = repo.path().to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(["-C", rp]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let before = fetch_specs(repo.path());
        let base = TempDir::new().unwrap();

        // A local `x` already exists, so the checkout fails: no config write
        // for a doomed create.
        git(&["update-ref", "refs/remotes/origin/x", "HEAD"]);
        git(&["branch", "x"]);
        match create_worktree_from_branch(rp, "r1", "ws1", base.path(), "origin/x") {
            WorktreeResult::Fallback { reason } => assert!(reason.contains("already exists"), "{reason}"),
            WorktreeResult::Created { .. } => panic!("a local x must block the checkout"),
        }
        assert_eq!(fetch_specs(repo.path()), before);

        // Another remote's branch is no business of origin's refspecs.
        git(&["remote", "add", "upstream", rp]);
        git(&["update-ref", "refs/remotes/upstream/y", "HEAD"]);
        match create_worktree_from_branch(rp, "r1", "ws2", base.path(), "upstream/y") {
            WorktreeResult::Created { branch_name, .. } => assert_eq!(branch_name, "y"),
            WorktreeResult::Fallback { reason } => panic!("upstream/y must check out: {reason}"),
        }
        assert_eq!(fetch_specs(repo.path()), before);
    }

    #[test]
    fn worktree_add_runs_git_non_interactively() {
        // A checkout that reaches the network (a hook, an LFS smudge) must not
        // prompt on the terminal the TUI owns.
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        let rp = repo.path().to_str().unwrap();
        let hooks = repo.path().join("hooks");
        let log = repo.path().join("env.log");
        let hook = format!(
            "#!/bin/sh\nprintf '%s|%s|%s|%s|%s\\n' \"${{GIT_TERMINAL_PROMPT-UNSET}}\" \
             \"${{GIT_ASKPASS-UNSET}}\" \"${{GIT_SSH_COMMAND-UNSET}}\" \
             \"${{GIT_HTTP_LOW_SPEED_TIME-UNSET}}\" \"${{GCM_INTERACTIVE-UNSET}}\" >> {}\n",
            crate::git::shell_quote(log.to_str().unwrap())
        );
        write_file(&hooks, "post-checkout", &hook);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(hooks.join("post-checkout"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        // Local, so it beats a hooksPath in the global config the tests inherit.
        Command::new("git").args(["-C", rp, "config", "core.hooksPath", hooks.to_str().unwrap()]).output().unwrap();
        Command::new("git").args(["-C", rp, "branch", "feat"]).output().unwrap();

        assert!(matches!(create_worktree(rp, "r1", "a", base.path()), WorktreeResult::Created { .. }));
        let from_branch = create_worktree_from_branch(rp, "r1", "b", base.path(), "feat");
        assert!(matches!(from_branch, WorktreeResult::Created { .. }));

        // A low-speed time the user configured wins over kommand0's.
        let user_time = Command::new("git")
            .args(["-C", rp, "config", "--get-regexp", r"^http\..*lowspeedtime$"])
            .output()
            .unwrap()
            .status
            .success();
        let env = std::fs::read_to_string(&log).unwrap();
        assert_eq!(env.lines().count(), 2, "one line per worktree add: {env}");
        for line in env.lines() {
            assert!(line.starts_with("0||"), "no terminal prompt and no askpass helper: {line}");
            let fields: Vec<&str> = line.split('|').collect();
            assert!(fields[2].contains("BatchMode=yes"), "ssh can't prompt: {line}");
            // (Proves the set only when the developer's shell doesn't export
            // GCM_INTERACTIVE=never itself; CI's doesn't.)
            assert_eq!(fields[4], "never", "nor Git Credential Manager: {line}");
            if !user_time {
                assert_ne!(fields[3], "UNSET", "a stalled https transfer gives up: {line}");
            }
        }
    }

    // --- worktree file copy --------------------------------------------------

    #[test]
    fn manifest_copies_root_file_and_nested_dir() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), ".worktree-copy", "root.txt\nconfig/app/x.json\n");
        write_file(root.path(), "root.txt", "r");
        write_file(root.path(), "config/app/x.json", "j");
        // A sibling not listed in the manifest must NOT be copied.
        write_file(root.path(), "config/app/other.json", "o");

        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert_eq!(std::fs::read_to_string(dest.path().join("root.txt")).unwrap(), "r");
        // The multi-level nested path is preserved.
        assert_eq!(std::fs::read_to_string(dest.path().join("config/app/x.json")).unwrap(), "j");
        assert!(!dest.path().join("config/app/other.json").exists(), "unlisted sibling not copied");
    }

    #[test]
    fn manifest_ignores_blank_lines_and_comments() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        let manifest = "# a comment\n\n   \nkeep.txt\n  # indented comment\n";
        write_file(root.path(), ".worktree-copy", manifest);
        write_file(root.path(), "keep.txt", "k");

        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert_eq!(std::fs::read_to_string(dest.path().join("keep.txt")).unwrap(), "k");
    }

    #[test]
    fn recursive_glob_preserves_depth() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), ".worktree-copy", "src/**/*.rs\n");
        write_file(root.path(), "src/a.rs", "a");
        write_file(root.path(), "src/deep/b.rs", "b");
        write_file(root.path(), "src/deep/deeper/c.rs", "c");
        write_file(root.path(), "src/notrust.txt", "x");

        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert_eq!(std::fs::read_to_string(dest.path().join("src/a.rs")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(dest.path().join("src/deep/b.rs")).unwrap(), "b");
        let c = std::fs::read_to_string(dest.path().join("src/deep/deeper/c.rs")).unwrap();
        assert_eq!(c, "c");
        assert!(!dest.path().join("src/notrust.txt").exists(), "non-.rs not matched");
    }

    #[test]
    fn absent_manifest_falls_back_to_env_glob() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        // No .worktree-copy -> fallback to `.env*`.
        write_file(root.path(), ".env", "1");
        write_file(root.path(), ".env.local", "2");
        write_file(root.path(), ".env.x", "3");
        write_file(root.path(), "notenv", "no");

        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert_eq!(std::fs::read_to_string(dest.path().join(".env")).unwrap(), "1");
        assert_eq!(std::fs::read_to_string(dest.path().join(".env.local")).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(dest.path().join(".env.x")).unwrap(), "3");
        assert!(!dest.path().join("notenv").exists(), "`.env*` must not match `notenv`");
    }

    #[test]
    fn empty_present_manifest_copies_nothing() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        // Present but all-blank/comment -> explicit "copy nothing", NO fallback.
        write_file(root.path(), ".worktree-copy", "# nothing here\n\n");
        write_file(root.path(), ".env", "secret");

        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert!(!dest.path().join(".env").exists(), "empty manifest must not fall back");
        assert!(std::fs::read_dir(dest.path()).unwrap().next().is_none(), "dest left empty");
    }

    #[test]
    fn bare_star_does_not_match_dotfiles() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), ".worktree-copy", "*\n");
        write_file(root.path(), "visible.txt", "v");
        write_file(root.path(), ".env", "secret");
        write_file(root.path(), ".gitignore", "ignored");

        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert_eq!(std::fs::read_to_string(dest.path().join("visible.txt")).unwrap(), "v");
        // require_literal_leading_dot: a bare `*` must not sweep dotfiles.
        assert!(!dest.path().join(".env").exists(), "bare * must not match .env");
        assert!(!dest.path().join(".gitignore").exists(), "bare * must not match .gitignore");
    }

    #[test]
    fn copy_pattern_is_best_effort_on_fs_error() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), "sub/x.txt", "x");
        // Pre-create `sub` in the destination as a *file*, so create_dir_all for
        // the match's parent fails -> the copy is skipped, no panic.
        std::fs::write(dest.path().join("sub"), "blocker").unwrap();

        // Must not panic.
        copy_pattern(root.path(), dest.path(), "sub/x.txt");

        // The blocker file is untouched (the copy was skipped, not forced).
        assert_eq!(std::fs::read_to_string(dest.path().join("sub")).unwrap(), "blocker");
    }

    #[test]
    fn copy_worktree_files_swallows_errors_and_keeps_going() {
        // Locks the invariant `finish_worktree_add` relies on: the copy entrypoint
        // it calls returns `()` and never propagates — so a copy failure can't flip
        // a `Created` worktree into a `Fallback`. (A real fault can't be injected
        // through `create_worktree` itself: the worktree is created and copied into
        // atomically, and the shared work-tree makes a dest-type collision
        // impossible, so we lock the contract at the function it invokes.)
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        // Manifest: a doomed pattern (its dest parent is a blocking file) followed
        // by a good one — the good copy must still happen after the failure.
        write_file(root.path(), ".worktree-copy", "sub/x.txt\nok.txt\n");
        write_file(root.path(), "sub/x.txt", "x");
        write_file(root.path(), "ok.txt", "good");
        std::fs::write(dest.path().join("sub"), "blocker").unwrap();

        // Returns `()`, must not panic.
        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert_eq!(std::fs::read_to_string(dest.path().join("sub")).unwrap(), "blocker", "failure skipped");
        assert_eq!(std::fs::read_to_string(dest.path().join("ok.txt")).unwrap(), "good", "later copy still ran");
    }

    #[test]
    fn traversal_guard_skips_parent_dir_match() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        // `secret.txt` sits OUTSIDE root, alongside it.
        let outside = root.path().parent().unwrap().join("secret.txt");
        std::fs::write(&outside, "leak").unwrap();
        // A real file under root so the glob's directory walk has somewhere to start.
        write_file(root.path(), "inside/here.txt", "ok");

        // Pattern resolves to `<root>/inside/../../secret.txt`; strip_prefix(root)
        // succeeds (leaves `inside/../../secret.txt`) but the `..` components trip
        // the guard, so nothing escaping is written.
        copy_pattern(root.path(), dest.path(), "inside/../../secret.txt");

        assert!(std::fs::read_dir(dest.path()).unwrap().next().is_none(), "no escaping copy");
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn copy_recursive_skips_symlinks() {
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), "real.txt", "r");
        #[cfg(unix)]
        {
            let link = root.path().join("link.txt");
            std::os::unix::fs::symlink(root.path().join("real.txt"), &link).unwrap();
            copy_recursive(&link, &dest.path().join("link.txt")).unwrap();
            assert!(!dest.path().join("link.txt").exists(), "symlink skipped, not followed");
        }
        // A regular file still copies (sanity that we only special-case symlinks).
        copy_recursive(&root.path().join("real.txt"), &dest.path().join("real.txt")).unwrap();
        assert_eq!(std::fs::read_to_string(dest.path().join("real.txt")).unwrap(), "r");
    }

    #[test]
    fn manifest_copies_a_whole_directory_subtree() {
        // A pattern matching a DIRECTORY exercises copy_recursive's dir arm
        // (read_dir recursion); a symlink found *inside* it is skipped.
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), "assets/a.txt", "a");
        write_file(root.path(), "assets/nested/b.txt", "b");
        write_file(root.path(), ".worktree-copy", "assets\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path().join("assets/a.txt"), root.path().join("assets/link.txt")).unwrap();

        copy_worktree_files(root.path().to_str().unwrap(), dest.path().to_str().unwrap());

        assert_eq!(std::fs::read_to_string(dest.path().join("assets/a.txt")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(dest.path().join("assets/nested/b.txt")).unwrap(), "b", "subtree copied recursively");
        #[cfg(unix)]
        assert!(!dest.path().join("assets/link.txt").exists(), "symlink inside a copied dir is skipped");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_source_dir_does_not_escape() {
        // `glob` follows symlinked dirs, so a match can resolve outside the repo
        // with a clean `rel`. The canonical-containment guard must reject it.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "LEAKED").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let dest = TempDir::new().unwrap();

        // A direct cross and a recursive sweep must both copy nothing from outside.
        copy_pattern(&root, dest.path(), "link/*");
        copy_pattern(&root, dest.path(), "**/*");

        assert!(!dest.path().join("link/secret.txt").exists(), "no copy through a symlinked dir");
        assert!(std::fs::read_dir(dest.path()).unwrap().next().is_none(), "nothing escaped into the worktree");
    }

    #[cfg(unix)]
    #[test]
    fn dest_symlink_is_not_followed() {
        // A pre-existing symlinked dir at the dest path must not redirect the
        // write outside the worktree.
        let root = TempDir::new().unwrap();
        write_file(root.path(), "cfg/app.conf", "x");
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("wt");
        std::fs::create_dir(&dest).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("cfg")).unwrap();

        copy_pattern(root.path(), &dest, "cfg/app.conf");

        assert!(!outside.join("app.conf").exists(), "did not write through the dest symlink");
    }

    #[test]
    fn matching_is_case_sensitive() {
        // Unlike glob's case-insensitive Default, wildcard matching is
        // case-sensitive (zsh-like). A LITERAL pattern can't test this — a
        // case-insensitive filesystem resolves it regardless — so use a wildcard.
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), "config.txt", "c");

        // Wrong-case extension must not match (would copy under glob's Default).
        copy_pattern(root.path(), dest.path(), "*.TXT");
        assert!(!dest.path().join("config.txt").exists(), "wrong-case wildcard must not match");

        // Sanity: the correct case still matches, so we didn't just break globbing.
        copy_pattern(root.path(), dest.path(), "*.txt");
        assert_eq!(std::fs::read_to_string(dest.path().join("config.txt")).unwrap(), "c");
    }

    #[test]
    fn bad_glob_pattern_is_skipped() {
        // An invalid glob (unclosed `[`) must not panic and must copy nothing.
        let root = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        write_file(root.path(), "a.txt", "a");

        copy_pattern(root.path(), dest.path(), "[");

        assert!(std::fs::read_dir(dest.path()).unwrap().next().is_none());
    }

    #[test]
    fn create_worktree_copies_env_into_worktree() {
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        init_git_repo(repo.path());
        // No manifest -> fallback copies `.env*` into the new worktree.
        write_file(repo.path(), ".env", "API=1");

        match create_worktree(repo.path().to_str().unwrap(), "r1", "ws", base.path()) {
            WorktreeResult::Created { worktree_path, .. } => {
                let env = std::fs::read_to_string(Path::new(&worktree_path).join(".env")).unwrap();
                assert_eq!(env, "API=1", ".env copied into the worktree on the Created arm");
            }
            WorktreeResult::Fallback { reason } => panic!("expected Created, got: {reason}"),
        }
    }

    #[test]
    fn fallback_worktree_copies_nothing() {
        // A non-git dir yields WorktreeResult::Fallback; the copy must not run
        // (no worktree exists). `.env` present proves we don't copy on Fallback.
        let repo = TempDir::new().unwrap();
        let base = TempDir::new().unwrap();
        write_file(repo.path(), ".env", "API=1");

        let worktree_dir = base.path().join("worktrees").join("r1").join("ws");
        match create_worktree(repo.path().to_str().unwrap(), "r1", "ws", base.path()) {
            WorktreeResult::Fallback { .. } => {
                assert!(!worktree_dir.exists(), "no worktree created, nothing copied");
            }
            WorktreeResult::Created { .. } => panic!("expected Fallback for a non-git dir"),
        }
    }
}
