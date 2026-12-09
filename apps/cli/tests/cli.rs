//! Integration tests for the `kmd` CLI: run the real binary against an isolated
//! state dir (and a temp git repo + `gh` stub for the git-lifecycle commands).

use std::path::Path;
use std::process::{Command, Output};

/// What kommand0 appends to the ssh command its git runs (core's `SSH_OPTS`).
const SSH_OPTS: &str = "-oServerAliveInterval=10 -oServerAliveCountMax=3 -oBatchMode=yes";

fn run_git(cwd: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?} in {cwd:?} failed");
}

/// Run `kmd <args>` with `KOMMAND0_STATE_DIR` (and optional extra env) set.
fn kmd(state_dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kmd"));
    cmd.args(args)
        .env("KOMMAND0_STATE_DIR", state_dir)
        // Belt + braces: the exact-dir override already ignores it, but tests
        // must not depend on the developer's shell exporting a profile.
        .env_remove("KOMMAND0_PROFILE")
        // The config must be <state>/config.json, never the developer's file.
        .env_remove("KOMMAND0_CONFIG");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// Run `kmd <args>` from `cwd` with NO inherited kommand0 env —
/// `KOMMAND0_STATE_DIR`, `KOMMAND0_CONFIG`, and `KOMMAND0_PROFILE` removed
/// (`env` adds back what a test needs). A debug binary then resolves its base
/// dir to `<cwd>/.kommand0-dev`, so a per-test tempdir cwd isolates it
/// (parallel-safe: cwd is per-child). Tests using this are
/// `#[cfg(debug_assertions)]`-gated — under `cargo test --release` the binary
/// would resolve the developer's REAL data dir instead.
#[cfg(debug_assertions)]
fn kmd_at(cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kmd"));
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("KOMMAND0_STATE_DIR")
        .env_remove("KOMMAND0_CONFIG")
        .env_remove("KOMMAND0_PROFILE");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// Put a `git` shim first on PATH for a child process: `body` runs (the real
/// git is `"$real_git"` in it), then the real git. Returns the PATH value to
/// pass in the child's env (per-child, so this stays hermetic and parallel-safe).
fn git_shim(dir: &Path, body: &str) -> String {
    // Resolve the real git BEFORE the shim shadows it, or the shim exec's itself.
    let out = Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
    let real_git = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(!real_git.is_empty(), "no git on PATH");
    std::fs::create_dir_all(dir).unwrap();
    // Quoted: a git under a path with a space would otherwise split into words.
    write_stub(
        &dir.join("git"),
        &format!("#!/bin/sh\nreal_git=\"{real_git}\"\n{body}\nexec \"$real_git\" \"$@\"\n"),
    );
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default())
}

/// The `gh issue develop` stub three issue tests share: no linked branch yet,
/// then `create` pushes `123-add-thing` to origin and prints the
/// `…/tree/<branch>` line core parses.
fn gh_develop_stub(path: &Path) {
    write_stub(
        path,
        "#!/bin/sh\n\
         if [ \"$1\" = issue ] && [ \"$2\" = develop ] && [ \"$3\" = --list ]; then exit 0; fi\n\
         if [ \"$1\" = issue ] && [ \"$2\" = develop ]; then\n\
        \x20 git push -q origin HEAD:refs/heads/123-add-thing\n\
        \x20 printf 'github.com/o/r/tree/123-add-thing\\n'\n\
        \x20 exit 0\n\
         fi\n\
         exit 1\n",
    );
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// True if `pid` is a live process we can signal (`kill -0`).
fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .unwrap()
        .status
        .success()
}

/// The process group id of `pid` (via `ps`), or None if it's gone.
fn pgid_of(pid: u32) -> Option<u32> {
    let out = Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn write_stub(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A tracked repo (with a bare `origin` so pushes succeed) + a workspace on its
/// own branch (`feat`, named after the workspace), plus a spare branch nothing
/// has checked out. Returns the state dir.
fn setup(root: &Path) -> std::path::PathBuf {
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let repo = root.join("repo");
    let remote = root.join("remote.git");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&remote).unwrap();
    run_git(&remote, &["init", "--bare", "-b", "main"]);
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "t@t"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    run_git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);
    run_git(&repo, &["branch", "spare"]); // free for `--branch spare` to adopt
    run_git(&repo, &["remote", "add", "origin", remote.to_str().unwrap()]);

    let add = kmd(&state_dir, &[], &["repo", "add", repo.to_str().unwrap()]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    let create = kmd(
        &state_dir,
        &[],
        &["workspace", "create", "feat", "--repo", repo.to_str().unwrap()],
    );
    assert!(create.status.success(), "create: {}", String::from_utf8_lossy(&create.stderr));
    state_dir
}

#[test]
fn workspace_status_shows_the_branch() {
    // Uses a suffixed branch (`feat-2`) so the assertion can only match the
    // BRANCH column — with bare naming, a plain workspace's branch equals its
    // name and `contains` would pass off the NAME column.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = repo_with_branch_feat(tmp.path());
    let create = kmd(&state, &[], &["workspace", "create", "feat", "--repo", &repo]);
    assert!(create.status.success(), "create: {}", String::from_utf8_lossy(&create.stderr));
    let out = kmd(&state, &[], &["workspace", "status"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("BRANCH"), "has a header: {text}");
    assert!(text.contains("feat-2"), "shows the workspace's (suffixed) branch: {text}");
}

#[test]
fn workspace_create_from_an_existing_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "t@t"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    run_git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);
    run_git(&repo, &["branch", "feat/login"]); // an existing branch to adopt

    let add = kmd(&state_dir, &[], &["repo", "add", repo.to_str().unwrap()]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));

    let out = kmd(
        &state_dir,
        &[],
        &["workspace", "create", "--repo", repo.to_str().unwrap(), "--branch", "feat/login"],
    );
    assert!(out.status.success(), "create --branch: {}", String::from_utf8_lossy(&out.stderr));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("Fetching"), "a local branch needs no fetch: {err}");

    // The workspace adopted feat/login (no fresh fork).
    let status = kmd(&state_dir, &[], &["workspace", "status"]);
    assert!(stdout(&status).contains("feat/login"), "shows the adopted branch: {}", stdout(&status));

    // --branch with --no-worktree is a clear error.
    let bad = kmd(
        &state_dir,
        &[],
        &["workspace", "create", "x", "--repo", repo.to_str().unwrap(), "--branch", "feat/login", "--no-worktree"],
    );
    assert!(!bad.status.success(), "conflicting flags should fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("can't be combined"),
        "clear error: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn workspace_create_fetches_an_origin_only_branch() {
    // A branch pushed to origin by someone else (a bot, CI) was never fetched,
    // so only origin has it: `--branch` must fetch it, not fail "not found".
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    // A commit distinct from the clone's HEAD, so the check-out proves it came
    // from origin.
    let late = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "late"])
        .output()
        .unwrap();
    assert!(late.status.success(), "commit-tree: {}", String::from_utf8_lossy(&late.stderr));
    let late = String::from_utf8_lossy(&late.stdout).trim().to_string();
    // Typed bare and `origin/`-prefixed: the progress line names origin's
    // branch either way.
    for (typed, branch) in [("cat-bot/run-1", "cat-bot/run-1"), ("origin/cat-bot/run-2", "cat-bot/run-2")] {
        run_git(&repo, &["push", "-q", "origin", &format!("{late}:refs/heads/{branch}")]);
        run_git(&repo, &["update-ref", "-d", &format!("refs/remotes/origin/{branch}")]);
        // A local-path origin never asks gh for credentials, and `--branch`
        // makes no gh call of its own.
        let gh = tmp.path().join("gh");
        write_stub(&gh, "#!/bin/sh\necho \"gh must not run\" >&2\nexit 99\n");

        let out = kmd(
            &state,
            &[
                ("KOMMAND0_GH_BIN", gh.to_str().unwrap()),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ],
            &["workspace", "create", "--repo", repo.to_str().unwrap(), "--branch", typed],
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "create --branch {typed}: {err}");
        assert!(err.contains(&format!("Fetching {branch} from origin...")), "progress on stderr: {err}");
        assert!(!err.contains("gh must not run"), "{err}");

        let status = kmd(&state, &[], &["workspace", "status"]);
        assert!(stdout(&status).contains(branch), "shows the fetched branch: {}", stdout(&status));
        let tip = Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", &format!("refs/heads/{branch}")])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&tip.stdout).trim(), late, "checked out origin's commit");
    }
}

#[test]
fn the_gh_credential_helper_is_lent_only_to_a_github_origin() {
    // gh's helper answers any host but github.com with GH_ENTERPRISE_TOKEN, so
    // a GitLab origin must not get it. The shim stops every fetch before the
    // network: only the argv matters.
    const GHE: &str = "https://ghe.corp.invalid/o/r.git";
    // (origin url, $GH_HOST, gh's hosts.yml, the host the helper is scoped to)
    let rows = [
        ("https://github.com/o/r.git", "", "", Some("github.com")),
        ("https://gitlab.example.com/o/r.git", "", "", None),
        (GHE, "", "ghe.corp.invalid:\n    user: me\n", Some("ghe.corp.invalid")),
        (GHE, "ghe.corp.invalid", "", Some("ghe.corp.invalid")),
        (GHE, "", "github.com:\n    user: me\n", None),
    ];
    for (url, gh_host, hosts_yml, scoped) in rows {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let repo = tmp.path().join("repo");
        run_git(&repo, &["remote", "set-url", "origin", url]);
        let gh = tmp.path().join("gh");
        write_stub(&gh, "#!/bin/sh\nexit 99\n");
        let log = tmp.path().join("git.log");
        let path = git_shim(
            &tmp.path().join("shim"),
            &format!(
                "case \"$*\" in *\" fetch origin \"*) printf '%s\\n' \"$*\" >> \"{}\"; exit 1;; esac",
                log.display()
            ),
        );
        let gh_config = tmp.path().join("gh-config");
        std::fs::create_dir_all(&gh_config).unwrap();
        std::fs::write(gh_config.join("hosts.yml"), hosts_yml).unwrap();
        let out = kmd(
            &state,
            &[
                ("KOMMAND0_GH_BIN", gh.to_str().unwrap()),
                ("PATH", &path),
                ("GH_HOST", gh_host),
                ("GH_CONFIG_DIR", gh_config.to_str().unwrap()),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ],
            &["workspace", "create", "--repo", repo.to_str().unwrap(), "--branch", "feat/x"],
        );
        assert!(!out.status.success(), "{url}: the shim fails the fetch");
        let fetch = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(fetch.contains("fetch origin +refs/heads/feat/x:"), "{url}: no fetch logged: {fetch}");
        match scoped {
            Some(host) => {
                let helper = format!("-c credential.https://{host}.helper=!'{}' auth git-credential", gh.display());
                assert!(fetch.contains(&helper), "{url}: {fetch}");
            }
            None => assert!(!fetch.contains("credential."), "{url}: no helper: {fetch}"),
        }
    }
}

#[test]
fn workspace_create_reports_a_branch_it_cannot_check_out() {
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let gh = tmp.path().join("gh");
    write_stub(&gh, "#!/bin/sh\necho \"gh must not run\" >&2\nexit 99\n");
    let env = [
        ("KOMMAND0_GH_BIN", gh.to_str().unwrap()),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ];
    let before = stdout(&kmd(&state, &[], &["workspace", "status"]));
    // Another remote's ref is that remote's: never asked of origin.
    run_git(&repo, &["remote", "add", "upstream", repo.to_str().unwrap()]);

    // (branch, whether it is worth a fetch)
    for (branch, fetched) in [("ghost", true), ("a..b", false), (".hidden", false), ("upstream/x", false)] {
        let out = kmd(
            &state,
            &env,
            &["workspace", "create", "--repo", repo.to_str().unwrap(), "--branch", branch],
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{branch}: {err}");
        assert_eq!(err.contains(&format!("Fetching {branch} from origin")), fetched, "{branch}: {err}");
        if fetched {
            assert!(err.contains(&format!("couldn't fetch {branch}")), "{branch}: {err}");
        } else {
            assert!(err.contains("branch not found"), "{branch}: {err}");
        }
    }
    let after = stdout(&kmd(&state, &[], &["workspace", "status"]));
    assert_eq!(after, before, "no workspace was created");
}

#[test]
fn workspace_create_checks_the_name_before_fetching() {
    // A taken name is refused at once, not after waiting out a fetch, and
    // nothing is fetched for the doomed create.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let r = repo.to_str().unwrap();
    let env = [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")];
    let made = kmd(&state, &env, &["workspace", "create", "ws", "--repo", r, "--fork"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    run_git(&repo, &["push", "-q", "origin", "HEAD:refs/heads/late/x"]);
    run_git(&repo, &["update-ref", "-d", "refs/remotes/origin/late/x"]);

    let out = kmd(&state, &env, &["workspace", "create", "ws", "--repo", r, "--branch", "late/x"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("already exists"), "{err}");
    assert!(!err.contains("Fetching"), "{err}");
    let fetched = Command::new("git")
        .args(["-C", r, "show-ref", "--verify", "--quiet", "refs/remotes/origin/late/x"])
        .status()
        .unwrap();
    assert!(!fetched.success(), "nothing fetched for a doomed create");
}

/// A tracked repo with a real branch `feat` (no matching workspace yet). Returns
/// `(state_dir, repo_path_string)` for `create feat` detection tests.
fn repo_with_branch_feat(root: &Path) -> (std::path::PathBuf, String) {
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "t@t"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    run_git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);
    run_git(&repo, &["branch", "feat"]); // the existing branch to detect
    let repo_str = repo.to_str().unwrap().to_string();
    let add = kmd(&state_dir, &[], &["repo", "add", &repo_str]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    (state_dir, repo_str)
}

#[test]
fn workspace_create_over_existing_branch_forks_and_notes_when_non_interactive() {
    // A spawned `kmd` has no TTY, so `workspace create feat` (no --branch) hits the
    // non-interactive path: fork a suffixed branch (do NOT adopt `feat`) + stderr note.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = repo_with_branch_feat(tmp.path());

    let out = kmd(&state, &[], &["workspace", "create", "feat", "--repo", &repo]);
    assert!(out.status.success(), "create feat: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("branch 'feat' exists"),
        "prints the non-interactive fork note: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Forked, not adopted: bare `feat` exists, so the fork is exactly `feat-2`.
    let status = stdout(&kmd(&state, &[], &["workspace", "status", "feat"]));
    assert!(
        status.contains("feat-2") && !status.contains("feat-2-") && !status.contains("feat-3"),
        "forked exactly feat-2 (not adopted 'feat' or a further-suffixed variant): {status}"
    );
}

#[test]
fn workspace_create_with_fork_notes_the_suffixed_branch() {
    // --fork skips DETECTION (no checkout offer), not uniqueness: with `feat`
    // taken the fork lands on `feat-2`, and the note names it — otherwise the
    // user never learns the actual branch name.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = repo_with_branch_feat(tmp.path());

    let out = kmd(&state, &[], &["workspace", "create", "feat", "--repo", &repo, "--fork"]);
    assert!(out.status.success(), "create --fork: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("forked feat-2"),
        "--fork notes the branch it actually created: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let status = stdout(&kmd(&state, &[], &["workspace", "status", "feat"]));
    assert!(
        status.contains("feat-2") && !status.contains("feat-2-") && !status.contains("feat-3"),
        "forked exactly feat-2 (not adopted 'feat' or a further-suffixed variant): {status}"
    );
}

#[test]
fn non_interactive_note_names_the_actual_forked_branch() {
    // With `feat` AND `feat-2` taken, the fork suffixes to `feat-3`; the note
    // must name the branch actually created (read from `ws.branch_name`), not
    // a hardcoded first-suffix guess.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = repo_with_branch_feat(tmp.path());
    // Occupy the first fork candidate so `unique_branch_name` has to go further.
    run_git(std::path::Path::new(&repo), &["branch", "feat-2"]);

    let out = kmd(&state, &[], &["workspace", "create", "feat", "--repo", &repo]);
    assert!(out.status.success(), "create feat: {}", String::from_utf8_lossy(&out.stderr));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("forked feat-3"),
        "note names the real (suffixed) fork branch, not the first guess: {err}"
    );
}

#[test]
fn workspace_create_over_existing_branch_and_workspace_errors_without_a_note() {
    // Name that's BOTH an existing branch AND an existing workspace: the gate's
    // `validate_new_workspace_name` fails (name in use), so we fall through to
    // create's canonical "already exists" error — and never print a fork note.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = repo_with_branch_feat(tmp.path());

    // First create takes the name `feat` (forks the suffixed feat-2).
    let first = kmd(&state, &[], &["workspace", "create", "feat", "--repo", &repo]);
    assert!(first.status.success(), "first create: {}", String::from_utf8_lossy(&first.stderr));

    // Second create with the same name must fail without a misleading fork note.
    let dup = kmd(&state, &[], &["workspace", "create", "feat", "--repo", &repo]);
    assert!(!dup.status.success(), "duplicate name should fail");
    let err = String::from_utf8_lossy(&dup.stderr);
    assert!(err.contains("already exists"), "canonical error: {err}");
    assert!(!err.contains("forked"), "no misleading fork note: {err}");
}

#[test]
fn workspace_create_from_an_issue() {
    // Both surfaces resolve the same way: `--issue`, and a positional that
    // looks like an issue reference. Each row needs its own fixture: the
    // workspace is named after the branch, so a shared one would collide.
    for extra in [vec!["--issue", "123"], vec!["123"]] {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let repo = tmp.path().join("repo");
        let gh = tmp.path().join("gh");
        gh_develop_stub(&gh);
        let mut args = vec!["workspace", "create"];
        args.extend(extra.iter().copied());
        args.extend(["--repo", repo.to_str().unwrap()]);

        let out = kmd(&state, &[("KOMMAND0_GH_BIN", gh.to_str().unwrap())], &args);
        assert!(out.status.success(), "{extra:?}: {}", String::from_utf8_lossy(&out.stderr));
        // The workspace is named after the branch, not after the ref.
        let text = stdout(&out);
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            vec!["Created workspace: 123-add-thing (repo: repo)"],
            "{extra:?}: stdout stays pipeable"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("Resolving issue"), "{extra:?}: progress on stderr: {err}");
        assert!(
            err.contains("Created linked branch 123-add-thing on origin"),
            "{extra:?}: names the branch it created: {err}"
        );
    }
}

#[test]
fn the_linked_branch_fetch_never_asks_for_credentials() {
    // A PATH shim records how kommand0 actually invokes git: neither git (a
    // terminal or an askpass helper, which VS Code terminals set) nor ssh may
    // fall back to a prompt, which off the UI thread would hang past the
    // timeout.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    // A leftover local branch, so the divergence check actually runs: it is
    // skipped outright when there is nothing to shadow the fetched ref.
    run_git(&repo, &["branch", "123-add-thing"]);
    let gh = tmp.path().join("gh");
    gh_develop_stub(&gh);

    let log = tmp.path().join("git.log");
    let path = git_shim(
        &tmp.path().join("shim"),
        &format!(
            "printf '%s [%s][%s][%s][%s][%s][%s]\\n' \"$*\" \"${{GIT_TERMINAL_PROMPT-UNSET}}\" \
             \"${{GIT_SSH_COMMAND-UNSET}}\" \"${{GIT_ASKPASS-UNSET}}\" \"${{GCM_INTERACTIVE-UNSET}}\" \
             \"${{GIT_HTTP_LOW_SPEED_LIMIT-UNSET}}\" \"${{GIT_HTTP_LOW_SPEED_TIME-UNSET}}\" \
             >> \"{}\"",
            log.display()
        ),
    );

    let out = kmd(
        &state,
        &[
            ("KOMMAND0_GH_BIN", gh.to_str().unwrap()),
            ("PATH", &path),
            // A user's own GIT_SSH_COMMAND must survive, with batch mode added.
            ("GIT_SSH_COMMAND", "ssh -F /dev/null"),
            ("GIT_ASKPASS", "/opt/editor/askpass.sh"),
            // No `http.lowSpeed*` of the developer's own.
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ],
        &["workspace", "create", "--issue", "123", "--repo", repo.to_str().unwrap()],
    );
    assert!(out.status.success(), "create --issue: {}", String::from_utf8_lossy(&out.stderr));

    let recorded = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = recorded.lines().collect();
    let fetch = lines
        .iter()
        .position(|l| l.contains("fetch origin +refs/heads/123-add-thing:"))
        .unwrap_or_else(|| panic!("no fetch of the linked branch in:\n{recorded}"));
    // A local-path origin is no GitHub host, so gh lends it nothing (the
    // GitHub case is `the_gh_credential_helper_is_lent_only_to_a_github_origin`).
    assert!(!lines[fetch].contains("credential."), "no gh helper: {}", lines[fetch]);
    assert!(
        lines[fetch].contains(&format!("[0][ssh -F /dev/null {SSH_OPTS}][]")),
        "no terminal or askpass prompt, and batch mode and keepalives are appended to the \
         user's ssh command: {}",
        lines[fetch]
    );
    assert!(
        lines[fetch].contains(&format!("{SSH_OPTS}][][never]")),
        "nor a Git Credential Manager prompt: {}",
        lines[fetch]
    );
    // Only checkable when the developer's shell doesn't export its own.
    if std::env::var_os("GIT_HTTP_LOW_SPEED_LIMIT").is_none()
        && std::env::var_os("GIT_HTTP_LOW_SPEED_TIME").is_none()
    {
        assert!(lines[fetch].ends_with("[1][300]"), "a stalled https transfer gives up: {}", lines[fetch]);
    }
    let is_ancestor = lines
        .iter()
        .position(|l| l.contains("merge-base --is-ancestor"))
        .unwrap_or_else(|| panic!("no local-branch check in:\n{recorded}"));
    assert!(fetch < is_ancestor, "the local branch is judged against a fresh origin ref");
}

/// `kmd workspace create --issue 123` with `env`, on a fresh fixture and
/// without the developer's git config, returning the linked branch's fetch as
/// a git shim logged it: its argv, then
/// `[GIT_SSH_COMMAND][GIT_HTTP_LOW_SPEED_LIMIT][GIT_HTTP_LOW_SPEED_TIME]`.
fn issue_fetch(env: &[(&str, &str)]) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let gh = tmp.path().join("gh");
    gh_develop_stub(&gh);
    let log = tmp.path().join("git.log");
    let path = git_shim(
        &tmp.path().join("shim"),
        &format!(
            "printf '%s [%s][%s][%s]\\n' \"$*\" \"${{GIT_SSH_COMMAND-UNSET}}\" \
             \"${{GIT_HTTP_LOW_SPEED_LIMIT-UNSET}}\" \"${{GIT_HTTP_LOW_SPEED_TIME-UNSET}}\" \
             >> \"{}\"",
            log.display()
        ),
    );
    let mut env = env.to_vec();
    env.extend([
        ("KOMMAND0_GH_BIN", gh.to_str().unwrap()),
        ("PATH", path.as_str()),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ]);
    let args = ["workspace", "create", "--issue", "123", "--repo", repo.to_str().unwrap()];
    let out = kmd(&state, &env, &args);
    assert!(out.status.success(), "create --issue: {}", String::from_utf8_lossy(&out.stderr));
    let recorded = std::fs::read_to_string(&log).unwrap();
    let fetch = recorded.lines().find(|l| l.contains("fetch origin +refs/heads/123-add-thing:"));
    fetch.unwrap_or_else(|| panic!("no fetch of the linked branch in:\n{recorded}")).to_string()
}

#[test]
fn the_fetch_keeps_a_users_git_ssh_and_stall_time() {
    // GIT_SSH is a program, not a command line, and the GIT_SSH_COMMAND kommand0
    // sets would shadow it; a stall time the user exported stands, and git
    // needs both halves, so kommand0 still sets the other.
    let env = [
        ("GIT_SSH_COMMAND", ""),
        ("GIT_SSH", "/opt/my tools/ssh"),
        ("GIT_HTTP_LOW_SPEED_TIME", "600"),
    ];
    let fetch = issue_fetch(&env);
    assert!(fetch.contains(&format!("['/opt/my tools/ssh' {SSH_OPTS}]")), "{fetch}");
    if std::env::var_os("GIT_HTTP_LOW_SPEED_LIMIT").is_none() {
        assert!(fetch.ends_with("[1][600]"), "{fetch}");
    }
}

#[test]
fn a_plink_variant_gets_no_openssh_options() {
    // Read from the environment, as git reads it.
    let env =
        [("GIT_SSH_COMMAND", ""), ("GIT_SSH", "/opt/my tools/ssh"), ("GIT_SSH_VARIANT", "plink")];
    let fetch = issue_fetch(&env);
    assert!(fetch.contains("['/opt/my tools/ssh']"), "{fetch}");
}

#[test]
fn the_fetch_keeps_the_repos_own_ssh_command() {
    // git's precedence: GIT_SSH_COMMAND beats core.sshCommand, so forcing batch
    // mode through the environment used to replace a repo-scoped identity with
    // the default key — and on this path that failure lands AFTER the linked
    // branch has been created on origin. An empty GIT_SSH_COMMAND reads as
    // absent (git would die on it anyway), which makes this deterministic no
    // matter what the developer has exported.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    run_git(&repo, &["config", "core.sshCommand", "ssh -i /k/deploy"]);
    let gh = tmp.path().join("gh");
    gh_develop_stub(&gh);

    let log = tmp.path().join("git.log");
    let path = git_shim(
        &tmp.path().join("shim"),
        &format!("printf '%s [%s]\\n' \"$*\" \"${{GIT_SSH_COMMAND-UNSET}}\" >> \"{}\"", log.display()),
    );

    let out = kmd(
        &state,
        &[
            ("KOMMAND0_GH_BIN", gh.to_str().unwrap()),
            ("PATH", &path),
            ("GIT_SSH_COMMAND", ""),
        ],
        &["workspace", "create", "--issue", "123", "--repo", repo.to_str().unwrap()],
    );
    assert!(out.status.success(), "create --issue: {}", String::from_utf8_lossy(&out.stderr));

    let recorded = std::fs::read_to_string(&log).unwrap();
    let fetch = recorded
        .lines()
        .find(|l| l.contains("fetch origin +refs/heads/123-add-thing:"))
        .unwrap_or_else(|| panic!("no fetch of the linked branch in:\n{recorded}"));
    assert!(
        fetch.ends_with(&format!("[ssh -i /k/deploy {SSH_OPTS}]")),
        "the repo's own ssh command survives, with kommand0's options appended: {fetch}"
    );
}

#[test]
fn refuses_the_linked_branch_when_the_local_branch_check_cannot_answer() {
    // A leftover local branch is adopted over the fetched ref, so kommand0 only
    // adopts one that already contains origin's tip. Every way the check can
    // fail to answer proves nothing, and adopting anyway would silently drop
    // what origin has: a signal leaves no exit code at all, while 128 is git's
    // "couldn't traverse" (an absent ref, but equally an unreadable object), so
    // neither may read as "not behind".
    for die in ["kill -9 $$", "exit 128"] {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let repo = tmp.path().join("repo");
        // The leftover local branch is what makes the check run at all.
        run_git(&repo, &["branch", "123-add-thing"]);
        let gh = tmp.path().join("gh");
        gh_develop_stub(&gh);
        let path = git_shim(
            &tmp.path().join("shim"),
            &format!("case \"$*\" in\n  *\"merge-base --is-ancestor\"*) {die} ;;\nesac"),
        );

        let out = kmd(
            &state,
            &[("KOMMAND0_GH_BIN", gh.to_str().unwrap()), ("PATH", &path)],
            &["workspace", "create", "--issue", "123", "--repo", repo.to_str().unwrap()],
        );
        assert!(!out.status.success(), "{die}: an unanswered check must not adopt the branch");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("behind or has diverged"), "{die}: {err}");
    }
}

#[test]
fn workspace_create_from_an_issue_reuses_a_linked_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    // origin must really have the branch: core fetches it, a --list row alone
    // is not enough.
    run_git(&repo, &["push", "-q", "origin", "HEAD:refs/heads/123-existing"]);
    let gh = tmp.path().join("gh");
    write_stub(
        &gh,
        "#!/bin/sh\nif [ \"$1\" = issue ] && [ \"$2\" = develop ] && [ \"$3\" = --list ]; then printf '123-existing\\thttps://github.com/o/r/tree/123-existing\\n'; exit 0; fi\nexit 1\n",
    );

    let out = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", gh.to_str().unwrap())],
        &["workspace", "create", "--issue", "#123", "--repo", repo.to_str().unwrap()],
    );
    assert!(out.status.success(), "create --issue: {}", String::from_utf8_lossy(&out.stderr));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("Using existing linked branch 123-existing"),
        "reports the reuse: {err}"
    );

    // The worktree is really on the linked branch (the BRANCH column, read
    // from the worktree itself).
    let status = stdout(&kmd(&state, &[], &["workspace", "status", "123-existing"]));
    let row = status.lines().nth(1).expect("one status row");
    assert_eq!(
        row.split_whitespace().nth(1),
        Some("123-existing"),
        "on the linked branch: {status}"
    );
}

#[test]
fn workspace_create_from_an_issue_reports_gh_failure() {
    // A PR number (or an unauthenticated gh) fails the lookup: surface gh's own
    // message and leave nothing behind.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let gh = tmp.path().join("gh");
    write_stub(
        &gh,
        "#!/bin/sh\nprintf 'GraphQL: Could not resolve to an Issue with the number of 118.\\n' >&2\nexit 1\n",
    );

    let out = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", gh.to_str().unwrap())],
        &["workspace", "create", "--issue", "118", "--repo", repo.to_str().unwrap()],
    );
    assert!(!out.status.success(), "a failed lookup must fail the command");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Could not resolve to an Issue"), "gh's own message: {err}");

    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(!list.contains("118"), "no workspace left behind: {list}");
}

#[test]
fn an_implicitly_detected_issue_ref_names_the_escape_hatch_when_it_fails() {
    // `kmd workspace create 123 --repo x` used to make a workspace called 123.
    // It now performs a lookup, so when that lookup fails the error has to say
    // how to get the old behaviour back — `--issue 123` failing does not, the
    // user asked for it.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let gh = "/nonexistent/definitely/not/gh";

    let implicit = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", gh)],
        &["workspace", "create", "123", "--repo", repo.to_str().unwrap()],
    );
    assert!(!implicit.status.success(), "the lookup failed, so the command must");
    let err = String::from_utf8_lossy(&implicit.stderr);
    assert!(err.contains("gh CLI not found"), "gh's own reason survives: {err}");
    assert!(err.contains("--fork"), "names the escape hatch: {err}");

    let explicit = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", gh)],
        &["workspace", "create", "--issue", "123", "--repo", repo.to_str().unwrap()],
    );
    assert!(!explicit.status.success(), "the same lookup, the same failure");
    let err = String::from_utf8_lossy(&explicit.stderr);
    assert!(err.contains("gh CLI not found"), "it reached the same failure: {err}");
    assert!(!err.contains("--fork"), "an explicit --issue needs no escape hatch: {err}");

    // A URL positional gets no hint either: `--fork` on a URL dies on the
    // workspace-name check instead, and a URL must stay out of the message.
    let url = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", gh)],
        &[
            "workspace",
            "create",
            "https://github.com/o/r/issues/123?access_token=SECRET",
            "--repo",
            repo.to_str().unwrap(),
        ],
    );
    assert!(!url.status.success(), "the lookup still runs for a URL");
    let err = String::from_utf8_lossy(&url.stderr);
    assert!(!err.contains("--fork"), "no wrong advice for a URL: {err}");
    assert!(!err.contains("SECRET"), "the pasted URL is never echoed back: {err}");
}

#[test]
fn workspace_create_suppresses_issue_detection() {
    // Anything that already says what branch to use means the positional is a
    // NAME. gh points at a nonexistent path, so any lookup would fail loudly.
    for extra in [vec!["--fork"], vec!["--no-worktree"], vec!["--branch", "spare"]] {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let repo = tmp.path().join("repo");
        let mut args = vec!["workspace", "create", "123"];
        args.extend(extra.iter().copied());
        args.extend(["--repo", repo.to_str().unwrap()]);

        let out = kmd(&state, &[("KOMMAND0_GH_BIN", "/nonexistent/definitely/not/gh")], &args);
        assert!(out.status.success(), "{extra:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(
            stdout(&out).contains("Created workspace: 123 "),
            "{extra:?}: a workspace literally named 123: {}",
            stdout(&out)
        );
        if extra[0] == "--branch" {
            let status = stdout(&kmd(&state, &[], &["workspace", "status", "123"]));
            let row = status.lines().nth(1).expect("one status row");
            assert_eq!(
                row.split_whitespace().nth(1),
                Some("spare"),
                "--branch still wins: {status}"
            );
        }
    }
}

#[test]
fn workspace_names_are_per_repo_and_ids_disambiguate() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let mk_repo = |name: &str| {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.email", "t@t"]);
        run_git(&dir, &["config", "commit.gpgsign", "false"]);
        run_git(&dir, &["config", "user.name", "t"]);
        std::fs::write(dir.join("a.txt"), "1").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-m", "init"]);
        dir
    };
    for repo in [mk_repo("alpha"), mk_repo("beta")] {
        let add = kmd(&state, &[], &["repo", "add", repo.to_str().unwrap()]);
        assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
        let create =
            kmd(&state, &[], &["workspace", "create", "dev", "--repo", repo.to_str().unwrap()]);
        assert!(
            create.status.success(),
            "the same name in another repo must succeed: {}",
            String::from_utf8_lossy(&create.stderr)
        );
    }

    // The bare name is ambiguous now: show refuses and names the remedy.
    let show = kmd(&state, &[], &["workspace", "show", "dev"]);
    assert!(!show.status.success(), "ambiguous bare name must fail");
    let err = String::from_utf8_lossy(&show.stderr);
    assert!(err.contains("use the ID"), "remedy named: {err}");

    // `workspace list` prints the ID as its first column; by ID, show hits
    // exactly the addressed repo's row.
    let list = stdout(&kmd(&state, &[], &["workspace", "list"]));
    let id = list
        .lines()
        .find(|l| l.contains("alpha"))
        .expect("alpha row listed")
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let show = kmd(&state, &[], &["workspace", "show", &id]);
    assert!(show.status.success(), "by-ID show: {}", String::from_utf8_lossy(&show.stderr));
    let out = stdout(&show);
    assert!(out.contains("dev") && out.contains("alpha"), "the right row shown: {out}");
}

/// Give `branch` one commit of its own in `dir` (its worktree, or the repo
/// itself, which switches to it and back), then squash-merge it into main.
fn squash_merge(repo: &Path, dir: &Path, branch: &str) {
    if dir == repo {
        run_git(repo, &["switch", branch]);
    }
    std::fs::write(dir.join(format!("{branch}.txt")), branch).unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", branch]);
    if dir == repo {
        run_git(repo, &["switch", "main"]);
    }
    run_git(repo, &["merge", "--squash", "--ff", branch]);
    run_git(repo, &["commit", "-m", &format!("squash {branch}")]);
}

/// [`setup`] with everything squash-merged into main: the loose `stale`
/// (deletable), `development` (protected by default) and the `feat`
/// workspace's branch. `spare` stays fresh. Returns `(state_dir, repo_path)`.
fn setup_for_repo_cleanup(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let state = setup(root);
    let repo = root.join("repo");
    for branch in ["stale", "development"] {
        run_git(&repo, &["branch", branch]);
        squash_merge(&repo, &repo, branch);
    }
    squash_merge(&repo, &workspace_dir(&state, "feat"), "feat");
    (state, repo)
}

/// `kmd repo cleanup <repo> <flags>` with a gh that fails like an exhausted
/// GitHub API quota and records every call in `<root>/gh.calls`.
fn repo_cleanup(state: &Path, repo: &Path, flags: &[&str], env: &[(&str, &str)]) -> Output {
    let gh = state.parent().unwrap().join("gh");
    write_stub(
        &gh,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.calls\"\necho 'GraphQL: API rate limit exceeded for user ID 1.' >&2\nexit 1\n",
    );
    let mut args = vec!["repo", "cleanup", repo.to_str().unwrap()];
    args.extend_from_slice(flags);
    let mut env = env.to_vec();
    env.push(("KOMMAND0_GH_BIN", gh.to_str().unwrap()));
    kmd(state, &env, &args)
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .output()
        .unwrap()
        .status
        .success()
}

/// The workspace's directory, as `workspace show` prints it.
fn workspace_dir(state: &Path, name: &str) -> std::path::PathBuf {
    let show = stdout(&kmd(state, &[], &["workspace", "show", name]));
    show.lines()
        .find_map(|l| l.strip_prefix("Dir:"))
        .expect("Dir line")
        .trim()
        .into()
}

/// The table row whose BRANCH column is `branch`, trailing whitespace trimmed.
fn row<'a>(table: &'a str, branch: &str) -> &'a str {
    table
        .lines()
        .find(|l| l.split_whitespace().next() == Some(branch))
        .unwrap_or_else(|| panic!("no row for {branch} in:\n{table}"))
        .trim_end()
}

#[test]
fn repo_cleanup_force_deletes_stale_branches_and_routes_the_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    let feat_dir = workspace_dir(&state, "feat");
    // A stale origin/main, so the run goes through the fetch before it decides
    // (gh's credential helper only answers over https, not for this origin).
    run_git(&repo, &["push", "origin", "main"]);
    run_git(&repo, &["update-ref", "refs/remotes/origin/main", "main~1"]);
    let out = repo_cleanup(&state, &repo, &["--force"], &[]);
    assert!(out.status.success(), "cleanup: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(text.contains("Deleted branch: stale"), "{text}");
    assert!(text.contains("Cleaned up workspace: feat"), "{text}");
    assert!(!branch_exists(&repo, "stale") && !branch_exists(&repo, "feat"), "both branches gone");
    assert!(branch_exists(&repo, "development"), "the protected branch survives");
    assert!(!feat_dir.exists(), "feat's worktree removed");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(!list.contains("feat"), "workspace row dropped: {list}");
    // The run fetched: origin/main caught up with main.
    run_git(&repo, &["merge-base", "--is-ancestor", "main", "refs/remotes/origin/main"]);
    // Idempotent: a second run finds nothing actionable and exits 0.
    let again = repo_cleanup(&state, &repo, &["--force"], &[]);
    assert!(again.status.success(), "rerun: {}", String::from_utf8_lossy(&again.stderr));
    assert!(stdout(&again).contains("Nothing to clean up."), "{}", stdout(&again));
    // Merged is decided from local git: GitHub's rate limit can't stop it.
    let calls = std::fs::read_to_string(tmp.path().join("gh.calls")).unwrap_or_default();
    assert!(calls.is_empty(), "gh was called:\n{calls}");
}

#[test]
fn repo_cleanup_dry_run_lists_and_deletes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    let feat_dir = workspace_dir(&state, "feat");
    let out = repo_cleanup(&state, &repo, &["--dry-run"], &[]);
    assert!(out.status.success(), "dry run: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert_eq!(text.lines().next(), Some(format!("{:<30} ACTION", "BRANCH").as_str()), "{text}");
    assert_eq!(row(&text, "stale"), format!("{:<30} delete", "stale"), "{text}");
    assert!(row(&text, "feat").ends_with("clean up workspace 'feat'"), "{text}");
    assert!(row(&text, "development").ends_with("skip: protected branch"), "{text}");
    for b in ["stale", "feat", "development"] {
        assert!(branch_exists(&repo, b), "{b} intact");
    }
    assert!(feat_dir.exists(), "worktree intact");

    // A configured list replaces the built-in default, so `[]` unprotects it.
    std::fs::write(state.join("config.json"), r#"{ "protected_branches": [] }"#).unwrap();
    let out = repo_cleanup(&state, &repo, &["--dry-run"], &[]);
    assert!(out.status.success(), "dry run: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(row(&text, "development").ends_with("delete"), "an empty list disables the default: {text}");
}

#[test]
fn repo_cleanup_aborts_on_invalid_config() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    std::fs::write(state.join("config.json"), "{ bad").unwrap();
    let out = repo_cleanup(&state, &repo, &["--dry-run"], &[]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("invalid"), "names the problem: {err}");
    assert!(!stdout(&out).contains("BRANCH"), "no table before the abort: {}", stdout(&out));
}

#[test]
fn repo_cleanup_refuses_non_interactive_without_force() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    let out = repo_cleanup(&state, &repo, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refusing to clean up without --force"), "{err}");
    for b in ["stale", "feat", "development"] {
        assert!(branch_exists(&repo, b), "{b} intact");
    }
}

#[test]
fn repo_cleanup_exits_1_when_a_routed_workspace_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    let feat_dir = workspace_dir(&state, "feat");
    std::fs::write(feat_dir.join("scratch.txt"), "wip").unwrap(); // untracked => dirty
    let out = repo_cleanup(&state, &repo, &["--force"], &[]);
    assert_eq!(out.status.code(), Some(1), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(text.contains("Deleted branch: stale"), "the plain delete still ran: {text}");
    assert!(text.contains("Could not clean up workspace feat"), "{text}");
    assert!(branch_exists(&repo, "feat") && feat_dir.exists(), "feat's branch and worktree survive");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(list.contains("feat"), "workspace row survives: {list}");
}

#[test]
fn repo_cleanup_routes_a_workspace_whose_worktree_was_pruned() {
    // The dir is gone AND git forgot the worktree, so the scan sees a bare
    // branch; routing by branch name still hands it to the workspace cleanup,
    // which deletes the branch and drops the state row instead of orphaning it.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    let feat_dir = workspace_dir(&state, "feat");
    std::fs::remove_dir_all(&feat_dir).unwrap();
    run_git(&repo, &["worktree", "prune"]);
    let out = repo_cleanup(&state, &repo, &["--force"], &[]);
    assert!(out.status.success(), "cleanup: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("Cleaned up workspace: feat"), "{}", stdout(&out));
    assert!(!branch_exists(&repo, "feat"), "branch gone");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(!list.contains("feat"), "workspace row dropped: {list}");
}

#[test]
fn repo_cleanup_follows_a_workspace_whose_worktree_moved() {
    // The scan still sees `feat` merged and checked out nowhere, routes it to
    // the workspace, and the workspace cleanup follows the dir to `elsewhere`
    // (fresh off `feat`, so the scan skips it as having no commits of its own).
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    let feat_dir = workspace_dir(&state, "feat");
    run_git(&feat_dir, &["switch", "-c", "elsewhere"]);
    let out = repo_cleanup(&state, &repo, &["--force"], &[]);
    assert!(out.status.success(), "cleanup: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(text.contains("Deleted branch: stale"), "{text}");
    assert!(
        text.contains("Cleaned up workspace: feat (branch feat is gone; now tracks elsewhere, worktree kept)"),
        "{text}"
    );
    assert!(!branch_exists(&repo, "feat") && feat_dir.exists(), "only the branch went");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(list.contains("feat"), "workspace row kept: {list}");
    let json = std::fs::read_to_string(state.join("state.json")).unwrap();
    assert!(json.contains("\"branch_name\": \"elsewhere\""), "{json}");
}

#[test]
fn repo_cleanup_dry_run_warns_when_the_default_branch_cannot_be_refreshed() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    run_git(&repo, &["push", "origin", "main"]);
    run_git(&repo, &["fetch", "origin"]);
    run_git(&repo, &["remote", "set-url", "origin", tmp.path().join("gone").to_str().unwrap()]);
    // A second note: each gets a warning line of its own.
    run_git(&repo, &["config", "extensions.partialclone", "origin"]);
    let out = repo_cleanup(&state, &repo, &["--dry-run"], &[]);
    assert!(out.status.success(), "dry run: {}", String::from_utf8_lossy(&out.stderr));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("warning: origin/main not refreshed"), "{err}");
    assert!(err.contains("warning: squash merges not detected in a partial clone"), "{err}");
    assert_eq!(err.matches("not refreshed").count(), 1, "said once, not also logged: {err}");
    let text = stdout(&out);
    assert!(text.starts_with("BRANCH"), "the table still prints: {text}");
}

#[test]
fn repo_cleanup_fails_closed_when_git_cannot_answer() {
    // Each git call the merged check makes for the squash-merged `stale`,
    // failing the way a broken git does (exit 128): stale is kept. Two of
    // them turn squash detection off, with a warning and nothing else.
    let unmerged = "skip: not merged into main";
    let arms: &[(&str, &str, &str, &str)] = &[
        ("merge-base", "*\" merge-base \"*", unmerged, ""),
        ("commit-tree", "*\" commit-tree \"*", unmerged, ""),
        ("cherry-mark", "*\"rev-list --cherry-mark\"*", unmerged, ""),
        // The version probe included.
        ("merge-tree", "*\" merge-tree \"*", unmerged, "(needs git 2.38 or newer)"),
        // Only the replay (it carries the merge config), past the capability check.
        ("replay", "*merge.default=text*merge-tree*", unmerged, ""),
        // A driver that can't be listed can't be overridden.
        ("drivers", "*\" config --list \"*", unmerged, "(couldn't read the merge driver config)"),
        ("reflog", "*\"reflog show\"*", "skip: no commits of its own", ""),
        // The dates a confirmed squash is checked against: the branch's own,
        // and those of every landing (one failing alone must not fail open).
        ("branch dates", "*\"--format=%ct\"*\"..\"*", unmerged, ""),
        ("landing dates", "*\"--no-walk\"*", unmerged, ""),
    ];
    for (what, pattern, want, squash_off) in arms {
        let tmp = tempfile::tempdir().unwrap();
        let (state, repo) = setup_for_repo_cleanup(tmp.path());
        let path =
            git_shim(&tmp.path().join("shim"), &format!("case \"$*\" in\n  {pattern}) exit 128 ;;\nesac"));
        let out = repo_cleanup(&state, &repo, &["--force"], &[("PATH", &path)]);
        assert!(out.status.success(), "{what}: {}", String::from_utf8_lossy(&out.stderr));
        let text = stdout(&out);
        assert!(row(&text, "stale").ends_with(want), "{what}: {text}");
        assert!(branch_exists(&repo, "stale"), "{what}: stale survives --force");
        let err = String::from_utf8_lossy(&out.stderr);
        if squash_off.is_empty() {
            assert!(!err.contains("squash merges not detected"), "{what}: {err}");
        } else {
            let warning = format!("warning: squash merges not detected {squash_off}");
            assert!(err.contains(&warning), "{what}: {err}");
            assert!(!err.contains(" WARN "), "{what}: nothing logged beside it: {err}");
        }
    }

    // The ancestor path, through a --no-ff merge.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    run_git(&repo, &["switch", "-c", "nff"]);
    std::fs::write(repo.join("nff.txt"), "nff").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "nff"]);
    run_git(&repo, &["switch", "main"]);
    run_git(&repo, &["merge", "--no-ff", "-m", "merge nff", "nff"]);
    let path = git_shim(
        &tmp.path().join("shim"),
        "case \"$*\" in\n  *\"rev-list --first-parent\"*) exit 128 ;;\nesac",
    );
    let out = repo_cleanup(&state, &repo, &["--force"], &[("PATH", &path)]);
    assert!(out.status.success(), "cleanup: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(row(&text, "nff").ends_with("skip: not merged into main"), "{text}");
    assert!(branch_exists(&repo, "nff"), "nff survives --force");
}

#[test]
fn workspace_cleanup_prints_a_failed_refresh_as_a_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    run_git(&repo, &["push", "origin", "main"]);
    run_git(&repo, &["fetch", "origin"]);
    run_git(&repo, &["remote", "set-url", "origin", tmp.path().join("gone").to_str().unwrap()]);
    let dir = workspace_dir(&state, "feat");
    std::fs::write(dir.join("f.txt"), "f").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "never merged"]);
    let out =
        kmd(&state, &[("KOMMAND0_GH_BIN", "false")], &["workspace", "cleanup", "feat", "--force"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = err.lines().collect();
    assert!(lines.iter().any(|l| l.starts_with("warning: origin/main not refreshed: ")), "{err}");
    let refusal = "Error: the branch isn't merged into origin/main; not cleaning up";
    assert!(lines.contains(&refusal), "the refusal is a line of its own: {err}");
}

#[test]
fn repo_cleanup_deletes_no_plain_branch_once_the_default_branch_is_rewound() {
    // Rewound after the scan pinned it (here: during the scan's reflog read,
    // once). The plain deletes stand down as one; the workspace row re-checks
    // on its own and, its squash gone, refuses too.
    let tmp = tempfile::tempdir().unwrap();
    let (state, repo) = setup_for_repo_cleanup(tmp.path());
    let path = git_shim(
        &tmp.path().join("shim"),
        "case \"$*\" in\n  *\"reflog show\"*) [ -e \"$0.done\" ] || { : > \"$0.done\"; \
         \"$real_git\" -C \"$2\" update-ref refs/heads/main main~1; } ;;\nesac",
    );
    let out = repo_cleanup(&state, &repo, &["--force"], &[("PATH", &path)]);
    assert_eq!(out.status.code(), Some(1), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    let refusal = "Could not delete branches: scan again: main was rewound or rewritten";
    assert!(text.contains(refusal), "{text}");
    assert!(text.contains("Could not clean up workspace feat"), "{text}");
    for b in ["stale", "feat"] {
        assert!(branch_exists(&repo, b), "{b} kept");
    }
}

#[test]
fn repo_cleanup_never_runs_a_merge_driver_under_an_inherited_git_config() {
    // `GIT_CONFIG` points `git config` alone at one file: the driver listing
    // missed the repo's drivers, and the replay then ran them.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let lines: String = (1..=8).map(|n| format!("{n}\n")).collect();
    let commit = |content: String, msg: &str| {
        std::fs::write(repo.join("f.txt"), content).unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", msg]);
    };
    commit(lines.clone(), "f");
    // A squash that needs no driver, which must still read merged: squash
    // detection didn't just switch itself off.
    run_git(&repo, &["switch", "-c", "added"]);
    std::fs::write(repo.join("new.txt"), "new").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "new"]);
    run_git(&repo, &["switch", "main"]);
    run_git(&repo, &["merge", "--squash", "--ff", "added"]);
    run_git(&repo, &["commit", "-m", "squash added"]);
    run_git(&repo, &["switch", "-c", "spied"]);
    commit(lines.replace("2\n", "two\n"), "two");
    run_git(&repo, &["switch", "main"]);
    // The replay needs a content merge, so it reaches the driver.
    commit(lines.replace("7\n", "seven\n"), "seven");
    run_git(&repo, &["merge", "--squash", "--ff", "spied"]);
    run_git(&repo, &["commit", "-m", "squash spied"]);
    let marker = tmp.path().join("driver-ran");
    run_git(&repo, &["config", "merge.spy.driver", &format!("touch '{}'", marker.display())]);
    std::fs::write(repo.join(".git/info/attributes"), "* merge=spy\n").unwrap();
    let _ = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "merge-tree", "--write-tree", "main^", "spied"])
        .output()
        .unwrap();
    assert!(marker.exists(), "the fixture really reaches the driver");
    std::fs::remove_file(&marker).unwrap();

    let empty = tmp.path().join("empty.gitconfig");
    std::fs::write(&empty, "").unwrap();
    let out = repo_cleanup(&state, &repo, &["--dry-run"], &[("GIT_CONFIG", empty.to_str().unwrap())]);
    assert!(out.status.success(), "dry run: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!marker.exists(), "the scan ran the repo's merge driver");
    let text = stdout(&out);
    assert!(row(&text, "spied").ends_with("skip: not merged into main"), "{text}");
    assert!(row(&text, "added").ends_with("delete"), "{text}");
}

#[test]
fn workspace_cleanup_refuses_when_the_branch_moves_mid_cleanup() {
    // kmd doesn't stop a live agent, so a commit can land while the cleanup
    // runs. Before the worktree goes: the status check commits, once.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let dir = workspace_dir(&state, "feat");
    squash_merge(&repo, &dir, "feat");
    let marker = tmp.path().join("fired");
    let path = git_shim(
        &tmp.path().join("shim"),
        &format!(
            "case \"$*\" in\n  *\"status --porcelain\"*) if [ ! -e '{m}' ]; then : > '{m}'; \
             \"$real_git\" -C \"$2\" commit -q --allow-empty -m moved; fi ;;\nesac",
            m = marker.display()
        ),
    );
    let out = kmd(
        &state,
        &[("PATH", &path), ("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("moved while it was being checked"), "{err}");
    assert!(dir.exists() && branch_exists(&repo, "feat"), "worktree and branch intact");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(list.contains("feat"), "workspace row survives: {list}");

    // After the worktree went, before the delete: the prune moves the branch.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    squash_merge(&repo, &workspace_dir(&state, "feat"), "feat");
    let tip = |rev: &str| {
        let out = Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", rev])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let merged = tip("refs/heads/feat");
    let path = git_shim(
        &tmp.path().join("shim"),
        "case \"$*\" in\n  *\"worktree prune\"*) new=$(\"$real_git\" -C \"$2\" commit-tree \
         -p refs/heads/feat -m moved 'refs/heads/feat^{tree}') && \
         \"$real_git\" -C \"$2\" update-ref refs/heads/feat \"$new\" ;;\nesac",
    );
    let out = kmd(
        &state,
        &[("PATH", &path), ("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    let reason = "worktree removed, but couldn't delete branch feat: moved since it was checked";
    assert!(err.contains(reason), "{err}");
    assert_eq!(tip("refs/heads/feat^"), merged, "feat is kept, at the commit made mid-cleanup");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(list.contains("feat"), "workspace row survives: {list}");
}

#[test]
fn workspace_cleanup_keeps_an_untracked_file_that_appears_at_the_last_moment() {
    // After the gate, inside `worktree remove`: only the `-c` kommand0 passes
    // there makes git's own check see it despite the config.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let dir = workspace_dir(&state, "feat");
    squash_merge(&repo, &dir, "feat");
    run_git(&repo, &["config", "status.showUntrackedFiles", "no"]);
    let late = dir.join("late.txt");
    let path = git_shim(
        &tmp.path().join("shim"),
        &format!("case \"$*\" in\n  *\"worktree remove\"*) : > '{}' ;;\nesac", late.display()),
    );
    let out = kmd(
        &state,
        &[("PATH", &path), ("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("couldn't remove the worktree"), "{err}");
    assert!(late.exists() && branch_exists(&repo, "feat"), "the file and the branch survive");
}

#[test]
fn workspace_cleanup_refuses_a_protected_branch_and_a_bad_config() {
    // Bare naming puts the workspace on branch `development`, which the
    // built-in default list protects; its squash merge would otherwise let the
    // cleanup through.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let create = kmd(
        &state,
        &[],
        &["workspace", "create", "development", "--repo", repo.to_str().unwrap()],
    );
    assert!(create.status.success(), "create: {}", String::from_utf8_lossy(&create.stderr));
    let dir = workspace_dir(&state, "development");
    squash_merge(&repo, &dir, "development");
    let cleanup = || {
        kmd(
            &state,
            &[("KOMMAND0_GH_BIN", "false")],
            &["workspace", "cleanup", "development", "--force"],
        )
    };

    let out = cleanup();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("protected branch"), "{err}");
    assert!(branch_exists(&repo, "development") && dir.exists(), "branch and worktree intact");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(list.contains("development"), "workspace row survives: {list}");

    std::fs::write(state.join("config.json"), "{ bad").unwrap();
    let out = cleanup();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("invalid"), "an unparseable config blocks the cleanup: {err}");
}

#[test]
fn cleanup_removes_a_merged_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    squash_merge(&tmp.path().join("repo"), &workspace_dir(&state, "feat"), "feat");
    let out = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert!(out.status.success(), "cleanup: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("Cleaned up"));

    // The workspace is gone from `workspace list`.
    let list = kmd(&state, &[], &["workspace", "list", "--all"]);
    assert!(!stdout(&list).contains("feat"), "workspace dropped: {}", stdout(&list));
}

#[test]
fn workspace_cleanup_keeps_a_workspace_created_while_it_ran() {
    // The cleanup's fetch can take up to 20 s, and a `workspace create` that
    // lands meanwhile must survive the save. The shim fires one from inside
    // `branch -D`, the last git call before the save (the nested kmd inherits
    // the hermetic state dir; `create` never runs `branch -D`, so no recursion).
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    squash_merge(&repo, &workspace_dir(&state, "feat"), "feat");
    let path = git_shim(
        &tmp.path().join("shim"),
        &format!(
            "if [ \"$3\" = branch ] && [ \"$4\" = -D ]; then \
             \"{}\" workspace create other --repo \"{}\" >\"$0.nested\" 2>&1; fi",
            env!("CARGO_BIN_EXE_kmd"),
            repo.display()
        ),
    );
    let out = kmd(
        &state,
        &[("PATH", &path), ("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert!(
        out.status.success(),
        "cleanup: {}{}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr)
    );
    let nested = std::fs::read_to_string(tmp.path().join("shim/git.nested")).unwrap_or_default();
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(
        list.contains("other"),
        "the workspace created mid-cleanup survives the save: {list}\n{nested}"
    );
    assert!(!list.contains("feat"), "the cleaned-up row is gone: {list}");
    assert!(!branch_exists(&repo, "feat"), "the cleanup itself still ran");
}

#[test]
fn cleanup_succeeds_when_the_id_is_shadowed() {
    // A workspace NAMED another workspace's id must not break cleanup: the
    // post-cleanup row drop matches the exact id only, so the right row goes
    // and the shadowing workspace (row + worktree) survives.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let list = stdout(&kmd(&state, &[], &["workspace", "list"]));
    let feat_id = list
        .lines()
        .find(|l| l.contains("feat"))
        .expect("feat row listed")
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let repo = tmp.path().join("repo");
    let shadow =
        kmd(&state, &[], &["workspace", "create", &feat_id, "--repo", repo.to_str().unwrap()]);
    assert!(shadow.status.success(), "shadow create: {}", String::from_utf8_lossy(&shadow.stderr));
    let show = stdout(&kmd(&state, &[], &["workspace", "show", "feat"]));
    let feat_dir = show
        .lines()
        .find(|l| l.starts_with("Dir:"))
        .expect("Dir line")
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();

    squash_merge(&repo, &workspace_dir(&state, "feat"), "feat");
    let out = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert!(out.status.success(), "cleanup: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("Cleaned up"));
    assert!(!std::path::Path::new(&feat_dir).exists(), "feat's worktree removed");

    // Exactly the id-matched row went ('feat' can't occur in a hex id, so a
    // bare contains is a safe row probe); the shadow survives with its worktree.
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(!list.contains("feat"), "feat row gone: {list}");
    assert!(list.contains(&feat_id), "shadow row (named the old id) survives: {list}");
    let show = stdout(&kmd(&state, &[], &["workspace", "show", &feat_id]));
    let shadow_dir = show
        .lines()
        .find(|l| l.starts_with("Dir:"))
        .expect("Dir line")
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    assert!(std::path::Path::new(&shadow_dir).exists(), "shadow worktree untouched");
}

#[test]
fn cleanup_follows_a_worktree_switched_to_another_branch() {
    // Only the merged branch goes; the dir stays and the row tracks the branch
    // checked out there.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    let dir = workspace_dir(&state, "feat");
    squash_merge(&repo, &dir, "feat");
    run_git(&dir, &["switch", "-c", "elsewhere"]);
    let out = kmd(
        &state,
        &[("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert!(out.status.success(), "cleanup: {}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(
        text.contains("Cleaned up workspace: feat (branch feat is gone; now tracks elsewhere, worktree kept)"),
        "{text}"
    );
    assert!(!branch_exists(&repo, "feat") && dir.exists(), "only the branch went");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(list.contains("feat"), "workspace row kept: {list}");
    // `workspace show` prints no branch, so the file is the oracle.
    let json = std::fs::read_to_string(state.join("state.json")).unwrap();
    assert!(json.contains("\"branch_name\": \"elsewhere\""), "{json}");
}

#[test]
fn workspace_cleanup_names_the_git_floor_when_show_ref_cannot_probe() {
    // A git without `show-ref --exists` (exit 129) can't tell a gone branch
    // from a failure: the row stays, and the refusal says what it needs.
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    let repo = tmp.path().join("repo");
    std::fs::remove_dir_all(workspace_dir(&state, "feat")).unwrap();
    run_git(&repo, &["update-ref", "-d", "refs/heads/feat"]);
    let path = git_shim(
        &tmp.path().join("shim"),
        "for a in \"$@\"; do [ \"$a\" = show-ref ] && exit 129; done",
    );
    let out = kmd(
        &state,
        &[("PATH", &path), ("KOMMAND0_GH_BIN", "false")],
        &["workspace", "cleanup", "feat", "--force"],
    );
    assert!(!out.status.success(), "refused: {}", stdout(&out));
    let text = format!("{}{}", stdout(&out), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("needs git 2.43 or newer"), "{text}");
    let list = stdout(&kmd(&state, &[], &["workspace", "list", "--all"]));
    assert!(list.contains("feat"), "workspace row kept: {list}");
}

#[test]
fn session_list_filters_by_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    // Seed two workspaces, each with one session.
    let json = serde_json::json!({
        "repos": [{ "id": "r1", "name": "demo", "path": "/tmp" }],
        "workspaces": [
            { "id": "w1", "name": "alpha", "repo_id": "r1", "working_dir": "/tmp", "active": true, "created_at": 0 },
            { "id": "w2", "name": "beta", "repo_id": "r1", "working_dir": "/tmp", "active": true, "created_at": 0 }
        ],
        "sessions": [
            { "id": "s-alpha", "workspace_id": "w1", "status": "Stopped", "pid": null, "log_file": "/tmp/a.log", "created_at": 0 },
            { "id": "s-beta", "workspace_id": "w2", "status": "Stopped", "pid": null, "log_file": "/tmp/b.log", "created_at": 0 }
        ]
    });
    std::fs::write(state_dir.join("state.json"), json.to_string()).unwrap();

    let out = kmd(&state_dir, &[], &["session", "list", "--workspace", "alpha"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("s-alpha"), "shows alpha's session: {text}");
    assert!(!text.contains("s-beta"), "hides beta's session: {text}");

    // No filter shows both.
    let all = stdout(&kmd(&state_dir, &[], &["session", "list"]));
    assert!(all.contains("s-alpha") && all.contains("s-beta"), "all: {all}");
}

#[test]
fn session_start_owns_its_group_and_stop_kills_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state = setup(tmp.path());
    // Stub `claude`: a sleep that outlives the start→stop window (kept short so a
    // mid-test failure leaves at most a ~5s orphan, not 30s).
    let stub = tmp.path().join("claude-stub");
    write_stub(&stub, "#!/bin/sh\nexec sleep 5\n");

    let start = kmd(
        &state,
        &[("KOMMAND0_CLAUDE_BIN", stub.to_str().unwrap())],
        &["session", "start", "feat"],
    );
    assert!(start.status.success(), "start: {}", String::from_utf8_lossy(&start.stderr));
    let pid: u32 = stdout(&start)
        .lines()
        .find_map(|l| l.strip_prefix("PID: "))
        .expect("start prints the PID")
        .trim()
        .parse()
        .expect("a numeric pid");

    // The child leads its OWN process group (process_group(0)) — without the fix
    // it would inherit kmd's group and `kill(-pgid)` would miss it.
    assert!(process_alive(pid), "child is running after start");
    assert_eq!(pgid_of(pid), Some(pid), "child is its own group leader");

    // Stop must actually kill it now that kill(-pgid) reaches the right group.
    let stop = kmd(&state, &[], &["session", "stop", "feat"]);
    assert!(stop.status.success(), "stop: {}", String::from_utf8_lossy(&stop.stderr));

    // Give the kernel a moment to reap the signalled child, then confirm it's gone.
    let mut gone = false;
    for _ in 0..30 {
        if !process_alive(pid) {
            gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(gone, "stop killed the child (pid {pid} still alive)");
}

#[cfg(debug_assertions)]
#[test]
fn profile_flag_isolates_state_and_default_equals_no_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("proj-alpha");
    std::fs::create_dir_all(&repo).unwrap();
    let repo_str = repo.to_str().unwrap();

    let add = kmd_at(tmp.path(), &[], &["--profile", "work", "repo", "add", repo_str]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));

    // Visible under the same profile, absent from the (default) profile.
    let work = stdout(&kmd_at(tmp.path(), &[], &["--profile", "work", "repo", "list"]));
    assert!(work.contains("proj-alpha"), "work profile sees the repo: {work}");
    // The global flag also parses AFTER the subcommand.
    let after = stdout(&kmd_at(tmp.path(), &[], &["repo", "list", "--profile", "work"]));
    assert!(after.contains("proj-alpha"), "flag after the subcommand: {after}");
    let plain_out = kmd_at(tmp.path(), &[], &["repo", "list"]);
    assert!(
        plain_out.status.success(),
        "plain list: {}",
        String::from_utf8_lossy(&plain_out.stderr)
    );
    let plain = stdout(&plain_out);
    assert!(!plain.contains("proj-alpha"), "default profile doesn't: {plain}");
    assert!(
        tmp.path().join(".kommand0-dev").join("profiles").join("work").join("state.json").exists(),
        "state landed under profiles/work/"
    );

    // `--profile default` is exactly the no-flag profile.
    let beta = tmp.path().join("proj-beta");
    std::fs::create_dir_all(&beta).unwrap();
    let add = kmd_at(tmp.path(), &[], &["repo", "add", beta.to_str().unwrap()]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    let dflt = stdout(&kmd_at(tmp.path(), &[], &["--profile", "default", "repo", "list"]));
    assert!(dflt.contains("proj-beta"), "--profile default == no flag: {dflt}");
}

#[test]
fn profile_flag_conflicts_with_state_dir_env() {
    let tmp = tempfile::tempdir().unwrap();
    let out = kmd(tmp.path(), &[], &["--profile", "work", "repo", "list"]);
    assert!(!out.status.success(), "env + --profile must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot be combined"),
        "clear conflict error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(debug_assertions)]
#[test]
fn profile_flag_rejects_an_invalid_name() {
    let tmp = tempfile::tempdir().unwrap();
    let out = kmd_at(tmp.path(), &[], &["--profile", "../evil", "repo", "list"]);
    assert!(!out.status.success(), "traversal name must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid profile name"),
        "clear validation error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(debug_assertions)]
#[test]
fn legacy_state_migrates_into_the_default_profile_once() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join(".kommand0-dev");
    std::fs::create_dir_all(&base).unwrap();
    let json = serde_json::json!({
        "repos": [{ "id": "r1", "name": "legacy-repo", "path": "/tmp" }],
        "workspaces": [],
        "sessions": []
    });
    std::fs::write(base.join("state.json"), json.to_string()).unwrap();

    let out = kmd_at(tmp.path(), &[], &["repo", "list"]);
    assert!(out.status.success(), "list: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("legacy-repo"), "migrated state visible: {}", stdout(&out));
    let migrated = base.join("profiles").join("default").join("state.json");
    assert!(migrated.exists(), "state.json moved under profiles/default/");
    assert!(!base.join("state.json").exists(), "root left clean");

    // Idempotent at the binary level: a second run changes nothing.
    let again = kmd_at(tmp.path(), &[], &["repo", "list"]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("legacy-repo"), "still listed: {}", stdout(&again));
    assert!(migrated.exists());
}

#[cfg(debug_assertions)]
#[test]
fn migration_is_skipped_when_state_dir_env_is_set() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join(".kommand0-dev");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("state.json"), "{}").unwrap();
    let other = tmp.path().join("other-state");
    std::fs::create_dir_all(&other).unwrap();

    let out = kmd_at(
        tmp.path(),
        &[("KOMMAND0_STATE_DIR", other.to_str().unwrap())],
        &["repo", "list"],
    );
    assert!(out.status.success(), "list: {}", String::from_utf8_lossy(&out.stderr));
    assert!(base.join("state.json").exists(), "legacy file untouched");
    assert!(!base.join("profiles").exists(), "no profiles/ dir created under the legacy base");
}

#[cfg(debug_assertions)]
#[test]
fn profile_env_var_selects_the_profile_and_the_flag_beats_it() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("proj-env");
    std::fs::create_dir_all(&repo).unwrap();
    let dev = tmp.path().join(".kommand0-dev");

    // KOMMAND0_PROFILE alone (as a profiled TUI exports it to its embedded
    // sessions) targets that profile.
    let add = kmd_at(
        tmp.path(),
        &[("KOMMAND0_PROFILE", "work")],
        &["repo", "add", repo.to_str().unwrap()],
    );
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    assert!(
        dev.join("profiles").join("work").join("state.json").exists(),
        "state landed under profiles/work/"
    );
    let plain = kmd_at(tmp.path(), &[], &["repo", "list"]);
    assert!(plain.status.success());
    assert!(
        !stdout(&plain).contains("proj-env"),
        "isolated from the default profile: {}",
        stdout(&plain)
    );

    // An explicit --profile beats the inherited variable.
    let other = kmd_at(
        tmp.path(),
        &[("KOMMAND0_PROFILE", "work")],
        &["--profile", "other", "repo", "add", repo.to_str().unwrap()],
    );
    assert!(other.status.success(), "add w/ flag: {}", String::from_utf8_lossy(&other.stderr));
    assert!(
        dev.join("profiles").join("other").join("state.json").exists(),
        "flag wins: state landed under profiles/other/"
    );
    let work = stdout(&kmd_at(tmp.path(), &[("KOMMAND0_PROFILE", "work")], &["repo", "list"]));
    assert!(work.contains("proj-env"), "work profile keeps its own repo: {work}");
}

#[cfg(debug_assertions)]
#[test]
fn migration_respects_a_config_env_override_end_to_end() {
    // Pins the env wire into migrate_legacy_profiles: with KOMMAND0_CONFIG
    // set, state migrates but config.json stays at the legacy root.
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join(".kommand0-dev");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("state.json"), r#"{"repos":[]}"#).unwrap();
    std::fs::write(base.join("config.json"), "{}").unwrap();
    let other_cfg = tmp.path().join("other-config.json");
    std::fs::write(&other_cfg, "{}").unwrap();

    let out = kmd_at(
        tmp.path(),
        &[("KOMMAND0_CONFIG", other_cfg.to_str().unwrap())],
        &["repo", "list"],
    );
    assert!(out.status.success(), "list: {}", String::from_utf8_lossy(&out.stderr));
    let dflt = base.join("profiles").join("default");
    assert!(dflt.join("state.json").exists(), "state migrated");
    assert!(base.join("config.json").exists(), "config.json stays at the root");
    assert!(!dflt.join("config.json").exists());

    // Without the override (fresh layout): both migrate.
    let tmp2 = tempfile::tempdir().unwrap();
    let base2 = tmp2.path().join(".kommand0-dev");
    std::fs::create_dir_all(&base2).unwrap();
    std::fs::write(base2.join("state.json"), r#"{"repos":[]}"#).unwrap();
    std::fs::write(base2.join("config.json"), "{}").unwrap();
    let out = kmd_at(tmp2.path(), &[], &["repo", "list"]);
    assert!(out.status.success(), "list: {}", String::from_utf8_lossy(&out.stderr));
    let dflt2 = base2.join("profiles").join("default");
    assert!(
        dflt2.join("state.json").exists() && dflt2.join("config.json").exists(),
        "both migrated without the override"
    );
    assert!(!base2.join("config.json").exists());
}

#[cfg(debug_assertions)]
#[test]
fn profile_rename_moves_state_and_rejects_occupied_target() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("proj-ren");
    std::fs::create_dir_all(&repo).unwrap();
    let add =
        kmd_at(tmp.path(), &[], &["--profile", "work", "repo", "add", repo.to_str().unwrap()]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));

    let out = kmd_at(tmp.path(), &[], &["profile", "rename", "work", "personal"]);
    assert!(out.status.success(), "rename: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("Renamed profile"), "summary printed: {}", stdout(&out));

    let personal = stdout(&kmd_at(tmp.path(), &[], &["--profile", "personal", "repo", "list"]));
    assert!(personal.contains("proj-ren"), "state followed the rename: {personal}");
    assert!(
        !tmp.path().join(".kommand0-dev").join("profiles").join("work").exists(),
        "old dir gone"
    );
    let work = stdout(&kmd_at(tmp.path(), &[], &["--profile", "work", "repo", "list"]));
    assert!(!work.contains("proj-ren"), "old profile name is fresh: {work}");

    // Renaming onto an existing profile is refused.
    let other = tmp.path().join("proj-other");
    std::fs::create_dir_all(&other).unwrap();
    let add =
        kmd_at(tmp.path(), &[], &["--profile", "other", "repo", "add", other.to_str().unwrap()]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    let dup = kmd_at(tmp.path(), &[], &["profile", "rename", "personal", "other"]);
    assert!(!dup.status.success(), "occupied target must fail");
    assert!(
        String::from_utf8_lossy(&dup.stderr).contains("already exists"),
        "clear error: {}",
        String::from_utf8_lossy(&dup.stderr)
    );
}

#[cfg(debug_assertions)]
#[test]
fn profile_rename_rewrites_worktree_and_session_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "t@t"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    run_git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);

    let add =
        kmd_at(tmp.path(), &[], &["--profile", "work", "repo", "add", repo.to_str().unwrap()]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    let create = kmd_at(
        tmp.path(),
        &[],
        &["--profile", "work", "workspace", "create", "feat", "--repo", repo.to_str().unwrap()],
    );
    assert!(create.status.success(), "create: {}", String::from_utf8_lossy(&create.stderr));

    // Seed a session row whose log path is the relative form
    // create_session_with_base stores when the base (the debug state dir) is
    // relative — pinning the base-verbatim rewrite arm alongside the
    // cwd-absolutized worktree arm.
    let state_path =
        tmp.path().join(".kommand0-dev").join("profiles").join("work").join("state.json");
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    let ws_id = v["workspaces"][0]["id"].as_str().unwrap().to_string();
    v["sessions"] = serde_json::json!([{
        "id": "s1", "workspace_id": ws_id, "claude_session_id": null, "pid": null,
        "status": "Stopped", "created_at": 0, "ended_at": null,
        "log_file": ".kommand0-dev/profiles/work/sessions/s1.log"
    }]);
    std::fs::write(&state_path, v.to_string()).unwrap();

    // Worktrees nest under the repo id (`worktrees/<repo-id>/<name>`); fetch
    // the id from `repo list` (prints `id name path`) to build expected paths.
    let list = kmd_at(tmp.path(), &[], &["--profile", "work", "repo", "list"]);
    assert!(list.status.success(), "repo list: {}", String::from_utf8_lossy(&list.stderr));
    let repo_id = stdout(&list).split_whitespace().next().unwrap().to_string();

    // Seed a Claude project store for the worktree under a REDIRECTED config
    // dir (never the real ~/.claude). The store dir name is claude's cwd
    // slug; the binary's stored worktree path is cwd-absolutized against the
    // child's canonical cwd, so compute the slug from the canonical path.
    let claude_slug = |path: &str| -> String {
        path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
    };
    let canon = tmp.path().canonicalize().unwrap();
    let old_wt = canon.join(format!(".kommand0-dev/profiles/work/worktrees/{repo_id}/feat"));
    let claude_dir = tmp.path().join("claude-config");
    let projects = claude_dir.join("projects");
    let old_store = projects.join(claude_slug(&old_wt.to_string_lossy()));
    std::fs::create_dir_all(&old_store).unwrap();
    std::fs::write(old_store.join("abc.jsonl"), "{}").unwrap();

    let out = kmd_at(
        tmp.path(),
        &[("CLAUDE_CONFIG_DIR", claude_dir.to_str().unwrap())],
        &["profile", "rename", "work", "personal"],
    );
    assert!(out.status.success(), "rename: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        stdout(&out).contains("2 worktree/session path(s) rewritten"),
        "count wired through to the summary: {}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("1 Claude project dir(s) migrated"),
        "claude migration in the summary: {}",
        stdout(&out)
    );

    // The Claude session store followed the worktree.
    let new_wt = canon.join(format!(".kommand0-dev/profiles/personal/worktrees/{repo_id}/feat"));
    let new_store = projects.join(claude_slug(&new_wt.to_string_lossy()));
    assert!(new_store.join("abc.jsonl").exists(), "store migrated with its transcript");
    assert!(!old_store.exists(), "old store dir gone");

    // The repo's gitdir link follows (repair ran)…
    let list =
        Command::new("git").args(["worktree", "list"]).current_dir(&repo).output().unwrap();
    let list = String::from_utf8_lossy(&list.stdout).to_string();
    assert!(
        list.contains(&format!("profiles/personal/worktrees/{repo_id}/feat")),
        "gitdir repaired: {list}"
    );

    // …and the profile's state carries both rewritten paths.
    let new_state = std::fs::read_to_string(
        tmp.path().join(".kommand0-dev").join("profiles").join("personal").join("state.json"),
    )
    .unwrap();
    assert!(
        new_state.contains(&format!("profiles/personal/worktrees/{repo_id}/feat")),
        "worktree path rewritten: {new_state}"
    );
    assert!(
        new_state.contains(".kommand0-dev/profiles/personal/sessions/s1.log"),
        "relative session log rewritten: {new_state}"
    );
    assert!(!new_state.contains("profiles/work/"), "no old-path residue: {new_state}");
}

#[test]
fn profile_rename_unavailable_with_state_dir_env() {
    let tmp = tempfile::tempdir().unwrap();
    let out = kmd(tmp.path(), &[], &["profile", "rename", "a", "b"]);
    assert!(!out.status.success(), "env-mode rename must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unavailable when KOMMAND0_STATE_DIR"),
        "clear error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Hold a flock on `<base>/locks/<name>.lock` from the test process: what a
/// running instance (shared) or an in-flight delete/rename (exclusive) holds.
#[cfg(debug_assertions)]
fn hold_lock(base: &Path, name: &str, exclusive: bool) -> nix::fcntl::Flock<std::fs::File> {
    use nix::fcntl::{Flock, FlockArg};
    let dir = base.join("locks");
    std::fs::create_dir_all(&dir).unwrap();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(format!("{name}.lock")))
        .unwrap();
    let arg =
        if exclusive { FlockArg::LockExclusiveNonblock } else { FlockArg::LockSharedNonblock };
    Flock::lock(file, arg).map_err(|(_, e)| e).unwrap()
}

#[cfg(debug_assertions)]
#[test]
fn profile_delete_force_removes_dir_and_worktrees_keeps_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "t@t"]);
    run_git(&repo, &["config", "commit.gpgsign", "false"]);
    run_git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1").unwrap();
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "init"]);

    let add =
        kmd_at(tmp.path(), &[], &["--profile", "work", "repo", "add", repo.to_str().unwrap()]);
    assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    let create = kmd_at(
        tmp.path(),
        &[],
        &["--profile", "work", "workspace", "create", "feat", "--repo", repo.to_str().unwrap()],
    );
    assert!(create.status.success(), "create: {}", String::from_utf8_lossy(&create.stderr));

    let out = kmd_at(tmp.path(), &[], &["profile", "delete", "work", "--force"]);
    assert!(out.status.success(), "delete: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("Deleted profile: work"), "summary printed: {}", stdout(&out));
    assert!(
        !tmp.path().join(".kommand0-dev").join("profiles").join("work").exists(),
        "profile dir gone"
    );
    let list = Command::new("git").args(["worktree", "list"]).current_dir(&repo).output().unwrap();
    let list = String::from_utf8_lossy(&list.stdout).to_string();
    assert!(!list.contains("profiles/work/"), "worktree deregistered: {list}");
    let branches = Command::new("git").args(["branch"]).current_dir(&repo).output().unwrap();
    assert!(
        String::from_utf8_lossy(&branches.stdout).contains("feat"),
        "branch kept: {}",
        String::from_utf8_lossy(&branches.stdout)
    );
}

#[cfg(debug_assertions)]
#[test]
fn profile_delete_refuses_without_force_non_interactive() {
    // A spawned kmd has no tty, so the no-force path exits 1 before touching
    // anything (this gate is also why the corrupt no-force flow is
    // core-tested only: the tty check fires first here).
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join(".kommand0-dev").join("profiles").join("work");
    std::fs::create_dir_all(&work).unwrap();
    let out = kmd_at(tmp.path(), &[], &["profile", "delete", "work"]);
    assert_eq!(out.status.code(), Some(1), "refusal exit code");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("refusing to delete without --force"),
        "clear error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(work.exists(), "untouched");
}

#[cfg(debug_assertions)]
#[test]
fn profile_delete_refuses_active_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".kommand0-dev");
    std::fs::create_dir_all(dev.join("profiles").join("default")).unwrap();
    std::fs::create_dir_all(dev.join("profiles").join("work")).unwrap();

    let refuse = |args: &[&str], env: &[(&str, &str)]| {
        let out = kmd_at(tmp.path(), env, args);
        assert!(!out.status.success(), "must refuse: {args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("cannot delete the active profile"),
            "honest message for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    // Plain kmd's own profile IS default.
    refuse(&["profile", "delete", "default", "--force"], &[]);
    // Self-aliased via the flag.
    refuse(&["--profile", "work", "profile", "delete", "work", "--force"], &[]);
    // Self-aliased via the env var (the embedded-session case).
    refuse(&["profile", "delete", "work", "--force"], &[("KOMMAND0_PROFILE", "work")]);
    assert!(dev.join("profiles").join("work").exists(), "nothing deleted");

    // The positive: deleting `default` from ANOTHER profile is allowed (the
    // next plain run just starts a fresh default).
    let out = kmd_at(
        tmp.path(),
        &[],
        &["--profile", "other", "profile", "delete", "default", "--force"],
    );
    assert!(out.status.success(), "delete default: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!dev.join("profiles").join("default").exists(), "default gone");
}

#[test]
fn profile_delete_unavailable_with_state_dir_env() {
    let tmp = tempfile::tempdir().unwrap();
    let out = kmd(tmp.path(), &[], &["profile", "delete", "x", "--force"]);
    assert!(!out.status.success(), "env-mode delete must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unavailable when KOMMAND0_STATE_DIR"),
        "clear error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(debug_assertions)]
#[test]
fn profile_delete_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let out = kmd_at(tmp.path(), &[], &["profile", "delete", "ghost", "--force"]);
    assert!(!out.status.success(), "missing profile must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not found"),
        "clear error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(debug_assertions)]
#[test]
fn profile_delete_force_on_corrupt_state_warns_prune() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join(".kommand0-dev").join("profiles").join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("state.json"), "{ not json").unwrap();

    let out = kmd_at(tmp.path(), &[], &["profile", "delete", "work", "--force"]);
    assert!(out.status.success(), "forced delete: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("git worktree prune"),
        "prune hint on stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!work.exists(), "dir gone");
}

#[cfg(debug_assertions)]
#[test]
fn profile_delete_refused_while_lock_held() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".kommand0-dev");
    std::fs::create_dir_all(dev.join("profiles").join("work")).unwrap();
    let _held = hold_lock(&dev, "work", false); // a running instance (shared)

    let out = kmd_at(tmp.path(), &[], &["profile", "delete", "work", "--force"]);
    assert!(!out.status.success(), "must refuse while an instance runs");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is in use by"),
        "clear error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dev.join("profiles").join("work").exists(), "dir intact");
}

#[cfg(debug_assertions)]
#[test]
fn kmd_refuses_startup_while_profile_locked_exclusively() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".kommand0-dev");
    let _held = hold_lock(&dev, "default", true); // a delete/rename in progress

    let out = kmd_at(tmp.path(), &[], &["repo", "list"]);
    assert!(!out.status.success(), "startup must refuse");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is locked"),
        "clear error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(debug_assertions)]
#[test]
fn env_mode_skips_locking() {
    // KOMMAND0_STATE_DIR (the exact-dir escape hatch) must never touch the
    // locks: an exclusive lock at the cwd base doesn't stop an env-mode run.
    // Pins the hermeticity contract the unit/e2e harnesses lean on.
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".kommand0-dev");
    let _held = hold_lock(&dev, "default", true);
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();

    let out = kmd_at(
        tmp.path(),
        &[("KOMMAND0_STATE_DIR", state.to_str().unwrap())],
        &["repo", "list"],
    );
    assert!(
        out.status.success(),
        "env mode ignores locks: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Env-mode `profile list` is honestly empty (no profiles tree), exit 0.
    let out = kmd(&state, &[], &["profile", "list"]);
    assert!(out.status.success(), "env-mode list: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).is_empty(), "no profiles tree in env mode: {}", stdout(&out));
}

#[cfg(debug_assertions)]
#[test]
fn profile_rename_refused_while_lock_held() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = tmp.path().join(".kommand0-dev");
    std::fs::create_dir_all(dev.join("profiles").join("work")).unwrap();
    let _held = hold_lock(&dev, "work", false);

    let out = kmd_at(tmp.path(), &[], &["profile", "rename", "work", "personal"]);
    assert!(!out.status.success(), "must refuse while an instance runs");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is in use by"),
        "clear error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dev.join("profiles").join("work").exists(), "nothing moved");
}

#[cfg(debug_assertions)]
#[test]
fn profile_rename_default_still_works() {
    // Pins the no-self-conflict rule: profile subcommands skip the startup
    // shared lock, so plain `kmd profile rename default x` keeps working. A
    // regression here means someone re-added the startup lock to them.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".kommand0-dev").join("profiles").join("default"))
        .unwrap();
    let out = kmd_at(tmp.path(), &[], &["profile", "rename", "default", "x"]);
    assert!(out.status.success(), "rename default: {}", String::from_utf8_lossy(&out.stderr));
    assert!(tmp.path().join(".kommand0-dev").join("profiles").join("x").exists(), "moved");
}

#[cfg(debug_assertions)]
#[test]
fn profile_list_prints_sorted_names() {
    let tmp = tempfile::tempdir().unwrap();
    let profiles = tmp.path().join(".kommand0-dev").join("profiles");
    std::fs::create_dir_all(profiles.join("bravo")).unwrap();
    std::fs::create_dir_all(profiles.join("alpha")).unwrap();
    std::fs::write(profiles.join("stray.txt"), "x").unwrap();

    let out = kmd_at(tmp.path(), &[], &["profile", "list"]);
    assert!(out.status.success(), "list: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "alpha\nbravo\n", "bare sorted names, dirs only");
}

/// A state dir tracking three empty git repos, added in the given order.
/// Returns `(state_dir, paths)`.
fn state_with_repos(root: &Path, names: &[&str]) -> std::path::PathBuf {
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    for name in names {
        let repo = root.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "t@t"]);
        run_git(&repo, &["config", "commit.gpgsign", "false"]);
        run_git(&repo, &["config", "user.name", "t"]);
        run_git(&repo, &["commit", "--allow-empty", "-m", "init"]);
        let add = kmd(&state_dir, &[], &["repo", "add", repo.to_str().unwrap()]);
        assert!(add.status.success(), "repo add: {}", String::from_utf8_lossy(&add.stderr));
    }
    state_dir
}

/// Repo names in the order `kmd repo list` printed them (`id  name  path`).
fn listed_repos(state: &Path) -> Vec<String> {
    let out = kmd(state, &[], &["repo", "list"]);
    assert!(out.status.success(), "repo list: {}", String::from_utf8_lossy(&out.stderr));
    stdout(&out)
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
        .collect()
}

#[test]
fn repo_list_defaults_to_the_order_repos_were_added() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state_with_repos(tmp.path(), &["zulu", "alpha", "mike"]);
    assert_eq!(listed_repos(&state), ["zulu", "alpha", "mike"]);
}

#[test]
fn repo_sort_switches_the_listed_order_and_reports_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state_with_repos(tmp.path(), &["zulu", "alpha", "mike"]);

    assert!(kmd(&state, &[], &["repo", "sort", "name-asc"]).status.success());
    assert_eq!(listed_repos(&state), ["alpha", "mike", "zulu"]);
    assert!(kmd(&state, &[], &["repo", "sort", "name-desc"]).status.success());
    assert_eq!(listed_repos(&state), ["zulu", "mike", "alpha"]);

    // With no argument it reports rather than changes.
    let shown = stdout(&kmd(&state, &[], &["repo", "sort"]));
    assert!(shown.contains("Z→A"), "reports the current mode: {shown}");
    assert_eq!(listed_repos(&state), ["zulu", "mike", "alpha"], "unchanged by a bare `sort`");

    // Date-added sorts use the add order, which survives a name sort.
    assert!(kmd(&state, &[], &["repo", "sort", "added-desc"]).status.success());
    assert_eq!(listed_repos(&state), ["mike", "alpha", "zulu"]);
}

#[test]
fn repo_move_while_sorted_freezes_the_listed_order_and_drops_the_sort() {
    // The headline flow, through the CLI: sort, nudge one repo, and that
    // becomes the saved order a later `sort manual` returns to.
    let tmp = tempfile::tempdir().unwrap();
    let state = state_with_repos(tmp.path(), &["zulu", "alpha", "mike"]);

    assert!(kmd(&state, &[], &["repo", "sort", "name-asc"]).status.success());
    assert_eq!(listed_repos(&state), ["alpha", "mike", "zulu"]);

    let moved = kmd(&state, &[], &["repo", "move", "alpha", "down"]);
    assert!(moved.status.success(), "move: {}", String::from_utf8_lossy(&moved.stderr));
    assert_eq!(listed_repos(&state), ["mike", "alpha", "zulu"]);
    let shown = stdout(&kmd(&state, &[], &["repo", "sort"]));
    assert!(shown.contains("manual"), "the move took over from the sort: {shown}");

    // A round trip through a sort comes back to the edited order.
    assert!(kmd(&state, &[], &["repo", "sort", "name-desc"]).status.success());
    assert_eq!(listed_repos(&state), ["zulu", "mike", "alpha"]);
    assert!(kmd(&state, &[], &["repo", "sort", "manual"]).status.success());
    assert_eq!(listed_repos(&state), ["mike", "alpha", "zulu"]);
}

#[test]
fn repo_move_at_the_edge_says_so_and_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state_with_repos(tmp.path(), &["zulu", "alpha"]);
    let out = kmd(&state, &[], &["repo", "move", "zulu", "up"]);
    assert!(out.status.success(), "a no-op move is not an error");
    assert!(stdout(&out).contains("already first"), "says why: {}", stdout(&out));
    assert_eq!(listed_repos(&state), ["zulu", "alpha"]);
}

#[test]
fn repo_move_rejects_an_unknown_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state_with_repos(tmp.path(), &["zulu"]);
    let out = kmd(&state, &[], &["repo", "move", "ghost", "up"]);
    assert!(!out.status.success(), "an unknown repo is an error");
}

#[test]
fn workspace_move_stays_inside_its_own_repo() {
    // Two repos, with the second repo's workspace created BETWEEN the first
    // repo's two, so the flat storage order interleaves them.
    let tmp = tempfile::tempdir().unwrap();
    let state = state_with_repos(tmp.path(), &["r1", "r2"]);
    for (name, repo) in [("zebra", "r1"), ("middle", "r2"), ("apple", "r1")] {
        let out = kmd(&state, &[], &["workspace", "create", name, "--repo", repo]);
        assert!(out.status.success(), "create {name}: {}", String::from_utf8_lossy(&out.stderr));
    }
    let listed = |state: &Path| -> Vec<String> {
        stdout(&kmd(state, &[], &["workspace", "list"]))
            .lines()
            .skip(1) // header
            .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
            .collect()
    };
    assert_eq!(listed(&state), ["zebra", "middle", "apple"]);

    // apple's only r1 sibling is zebra, two slots away in storage: moving it up
    // must swap with zebra and step over middle (r2) entirely.
    let out = kmd(&state, &[], &["workspace", "move", "apple", "up"]);
    assert!(out.status.success(), "move: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("Moved workspace"), "actually moved: {}", stdout(&out));
    assert_eq!(listed(&state), ["apple", "middle", "zebra"], "r2's middle stayed put");

    // Now apple IS r1's first, so there is nowhere further up to go.
    let out = kmd(&state, &[], &["workspace", "move", "apple", "up"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("already its repo's first"), "{}", stdout(&out));

    // middle is r2's only workspace, so it can never move.
    let out = kmd(&state, &[], &["workspace", "move", "middle", "up"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("already its repo's first"), "{}", stdout(&out));
}

#[test]
fn workspace_sort_reorders_the_list_and_is_independent_of_the_repo_sort() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state_with_repos(tmp.path(), &["r1"]);
    for name in ["zebra", "apple"] {
        assert!(
            kmd(&state, &[], &["workspace", "create", name, "--repo", "r1"]).status.success()
        );
    }
    let listed = |state: &Path| -> Vec<String> {
        stdout(&kmd(state, &[], &["workspace", "list"]))
            .lines()
            .skip(1)
            .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
            .collect()
    };
    assert_eq!(listed(&state), ["zebra", "apple"]);

    assert!(kmd(&state, &[], &["workspace", "sort", "name-asc"]).status.success());
    assert_eq!(listed(&state), ["apple", "zebra"]);

    // The repo sort is a separate setting and stays untouched.
    let shown = stdout(&kmd(&state, &[], &["repo", "sort"]));
    assert!(shown.contains("manual"), "repo sort untouched: {shown}");
}
