use crate::error::AppError;
use crate::git::conflict;
use crate::git::exec::{capture, capture_bytes, run_git, run_git_stdin, run_git_with_progress};
use crate::git::forge;
use crate::git::graph::assign_lanes;
use crate::git::parse;
use crate::git::types::{
    self as types, BranchInfo, CommitInfo, ConflictState, DiffHunk, DiffLine, FileDiff, FileStatus,
    GraphData, RebaseProgress, RewordImpact, StashInfo, TagInfo, UndoAction,
};
use crate::git::unity_yaml;
use git2::{BranchType, Repository, Sort};
use std::collections::HashMap;
use std::path::Path;
use tracing::warn;

const MAX_DIFF_LINES: usize = 50_000;

fn truncate_diff(mut diff: FileDiff) -> FileDiff {
    let total: usize = diff.hunks.iter().map(|h| h.lines.len()).sum();
    if total <= MAX_DIFF_LINES {
        return diff;
    }
    diff.is_truncated = true;
    diff.total_lines = total as u32;
    let mut remaining = MAX_DIFF_LINES;
    for hunk in &mut diff.hunks {
        if remaining == 0 {
            hunk.lines.clear();
        } else if hunk.lines.len() > remaining {
            hunk.lines.truncate(remaining);
            remaining = 0;
        } else {
            remaining -= hunk.lines.len();
        }
    }
    diff.hunks.retain(|h| !h.lines.is_empty());
    diff
}

/// Git's heuristic: a NUL byte in the first 8000 bytes means binary.
fn looks_binary(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = Vec::with_capacity(8000);
    std::fs::File::open(path)
        .and_then(|f| f.take(8000).read_to_end(&mut buf))
        .is_ok_and(|_| buf.contains(&0))
}

/// Get the repository display name from its path.
pub fn repo_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Resolve the git user identity (name + email) and determine its source.
///
/// Checks local → global → system config in priority order, matching
/// how git itself resolves `user.name` and `user.email`.
pub fn get_git_identity(path: &str) -> super::types::GitIdentity {
    // Try each scope in priority order
    let scopes = &["--local", "--global", "--system"];
    let scope_names = &["local", "global", "system"];

    let mut resolved_name: Option<(String, &str)> = None;
    let mut resolved_email: Option<(String, &str)> = None;

    for (scope_flag, scope_name) in scopes.iter().zip(scope_names.iter()) {
        if resolved_name.is_none() {
            if let Ok(val) = run_git(path, &["config", scope_flag, "user.name"], &[]) {
                let val = val.trim().to_string();
                if !val.is_empty() {
                    resolved_name = Some((val, scope_name));
                }
            }
        }
        if resolved_email.is_none() {
            if let Ok(val) = run_git(path, &["config", scope_flag, "user.email"], &[]) {
                let val = val.trim().to_string();
                if !val.is_empty() {
                    resolved_email = Some((val, scope_name));
                }
            }
        }
    }

    // The "source" is whichever scope provided the name (or email if no name)
    let source = resolved_name
        .as_ref()
        .or(resolved_email.as_ref())
        .map(|(_, s)| s.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    super::types::GitIdentity {
        name: resolved_name.map(|(v, _)| v).unwrap_or_default(),
        email: resolved_email.map(|(v, _)| v).unwrap_or_default(),
        source,
    }
}

/// Walk commits from HEAD, assign lanes, and return the full graph data.
///
/// # Thread safety
/// Opens a fresh `git2::Repository` per call (cheap, ~microseconds).
/// `git2::Repository` is NOT Send/Sync, so we cannot cache it across
/// async boundaries. Each function that needs repo access opens its own
/// instance inside a `spawn_blocking` closure and drops it before returning.
pub fn walk_commits(path: &str, limit: usize) -> Result<GraphData, AppError> {
    let mut repo = Repository::open(path)?;

    // Collect stash commit OIDs up front. A stash badge is anchored in the UI to
    // its base commit (the commit the stash was created on top of). If that base
    // commit is not reachable from any branch tip — e.g. the stash was made on a
    // since-deleted or rebased-away branch, or mid cherry-pick/rebase — it would
    // never enter the revwalk below and the stash would silently vanish from the
    // graph. We push each stash's base commit onto the revwalk so the anchor row
    // always exists. `stash_foreach` needs `&mut repo`, so gather OIDs before the
    // revwalk borrows `repo` immutably.
    let mut stash_oids: Vec<git2::Oid> = Vec::new();
    let _ = repo.stash_foreach(|_index, _message, oid| {
        stash_oids.push(*oid);
        true
    });

    let mut revwalk = repo.revwalk()?;
    revwalk.set_sorting(Sort::TOPOLOGICAL | Sort::TIME)?;

    // Push all branch tips so commits from all branches are visible,
    // not just those reachable from HEAD
    for (branch, _) in repo.branches(Some(BranchType::Local))?.flatten() {
        if let Some(oid) = branch.get().target() {
            let _ = revwalk.push(oid);
        }
    }
    for (branch, _) in repo.branches(Some(BranchType::Remote))?.flatten() {
        if let Some(oid) = branch.get().target() {
            let _ = revwalk.push(oid);
        }
    }
    // Fallback: also push HEAD in case it's detached
    let _ = revwalk.push_head();

    // Push each stash's base commit (first parent of the stash commit) so stashes
    // anchored to otherwise-unreachable commits still render. Pushing the stash
    // commit itself would add a spurious row, so resolve to parent 0 — which is
    // the same commit `list_stashes` reports as `parent_commit_id`.
    for stash_oid in &stash_oids {
        if let Ok(stash_commit) = repo.find_commit(*stash_oid) {
            if let Some(parent) = stash_commit.parent_ids().next() {
                let _ = revwalk.push(parent);
            }
        }
    }

    let mut commits: Vec<CommitInfo> = Vec::new();

    for (i, oid_result) in revwalk.enumerate() {
        if i >= limit {
            break;
        }

        let oid = oid_result?;
        let commit = repo.find_commit(oid)?;

        let author = commit.author();
        let message = commit.summary().unwrap_or("").to_string();
        let full_message = commit.message().unwrap_or("").to_string();
        let body = full_message
            .strip_prefix(commit.summary().unwrap_or(""))
            .unwrap_or("")
            .trim()
            .to_string();
        let co_authors = parse::co_authors(&full_message);

        let parent_ids: Vec<String> = commit.parent_ids().map(|p| p.to_string()).collect();

        let id = oid.to_string();
        let short_id = id[..7.min(id.len())].to_string();

        commits.push(CommitInfo {
            id,
            short_id,
            message,
            body,
            author_name: author.name().unwrap_or("Unknown").to_string(),
            author_email: author.email().unwrap_or("").to_string(),
            timestamp: commit.time().seconds(),
            parent_ids,
            co_authors,
            lane: 0, // will be assigned by graph algorithm
        });
    }

    let (edges, total_lanes) = assign_lanes(&mut commits);

    // Resolve the commit that HEAD points to (works for both branch and detached HEAD)
    let head_commit_id = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .map(|c| c.id().to_string());

    Ok(GraphData {
        commits,
        edges,
        total_lanes,
        head_commit_id,
    })
}

/// List all branches (local and remote).
/// Batch-compute ahead/behind counts for all local branches in a single subprocess.
///
/// Uses `git for-each-ref --format='%(refname:short)\t%(upstream:track)'` which outputs
/// lines like `main\t[ahead 3, behind 1]` or `feature\t` (no upstream).
struct BranchTracking {
    ahead: u32,
    behind: u32,
    upstream: Option<String>,
}

fn get_all_tracking(path: &str) -> HashMap<String, BranchTracking> {
    let mut map = HashMap::new();
    let text = match capture(
        path,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(upstream:short)\t%(upstream:track)",
            "refs/heads/",
        ],
        &[],
    ) {
        Ok(text) => text,
        Err(_) => return map,
    };
    for line in text.lines() {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let branch_name = parts[0];
        let upstream_short = parts[1]; // e.g. "origin/main" or ""
        let track = if parts.len() == 3 { parts[2] } else { "" };

        let upstream = if upstream_short.is_empty() {
            None
        } else {
            Some(upstream_short.to_string())
        };

        let mut ahead = 0u32;
        let mut behind = 0u32;

        if let Some(pos) = track.find("ahead ") {
            let rest = &track[pos + 6..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            ahead = rest[..end].parse().unwrap_or(0);
        }
        if let Some(pos) = track.find("behind ") {
            let rest = &track[pos + 7..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            behind = rest[..end].parse().unwrap_or(0);
        }

        map.insert(
            branch_name.to_string(),
            BranchTracking {
                ahead,
                behind,
                upstream,
            },
        );
    }

    map
}

pub fn list_branches(path: &str) -> Result<Vec<BranchInfo>, AppError> {
    let repo = Repository::open(path)?;

    // Get current HEAD ref for is_head detection and fast-forward checks
    let head_ref = repo.head().ok();
    let head_name = head_ref
        .as_ref()
        .and_then(|h| h.shorthand().map(|s| s.to_string()));
    let head_oid = head_ref
        .and_then(|h| h.peel_to_commit().ok())
        .map(|c| c.id());

    // Batch-fetch ahead/behind + upstream for all local branches (single subprocess)
    let tracking = get_all_tracking(path);

    // Branches held by another worktree (single subprocess). Filled here rather
    // than fetched separately by the UI so the badge needs no extra IPC.
    let worktrees = crate::git::worktree::branch_worktree_map(path);

    let mut branches = Vec::new();

    for branch_type in &[BranchType::Local, BranchType::Remote] {
        let is_remote = *branch_type == BranchType::Remote;

        for result in repo.branches(Some(*branch_type))? {
            let (branch, _) = result?;

            let name = match branch.name() {
                Ok(Some(n)) => n.to_string(),
                _ => continue,
            };

            // Skip HEAD -> origin/main style refs
            if name.contains("HEAD") {
                continue;
            }

            let branch_commit = branch.get().peel_to_commit().ok();
            let commit_id = branch_commit
                .as_ref()
                .map(|c| c.id().to_string())
                .unwrap_or_default();

            let short_commit_id = commit_id.get(..7).unwrap_or(&commit_id).to_string();

            let is_head = !is_remote && head_name.as_deref() == Some(&name);

            // Look up ahead/behind + upstream for local branches
            let (ahead, behind, upstream_name) = if !is_remote {
                match tracking.get(&name) {
                    Some(t) => (Some(t.ahead), Some(t.behind), t.upstream.clone()),
                    None => (Some(0), Some(0), None),
                }
            } else {
                (None, None, None)
            };

            // A rebase onto this branch would be a fast-forward if HEAD is
            // an ancestor of this branch's tip (i.e. the branch is strictly
            // ahead of HEAD with no divergence).
            let can_fast_forward = if !is_remote && !is_head {
                match (head_oid, branch_commit.as_ref()) {
                    (Some(head), Some(bc)) => {
                        repo.graph_descendant_of(bc.id(), head).unwrap_or(false)
                    }
                    _ => false,
                }
            } else {
                false
            };

            let worktree_path = if is_remote {
                None
            } else {
                worktrees.get(&name).cloned()
            };

            branches.push(BranchInfo {
                name,
                is_remote,
                is_head,
                commit_id,
                short_commit_id,
                ahead,
                behind,
                can_fast_forward,
                upstream_name,
                worktree_path,
            });
        }
    }

    // Sort: HEAD branch first, then local alphabetically, then remote alphabetically
    branches.sort_by(|a, b| {
        b.is_head
            .cmp(&a.is_head)
            .then(a.is_remote.cmp(&b.is_remote))
            .then(a.name.cmp(&b.name))
    });

    Ok(branches)
}

/// List refs (branches + tags) with the unix timestamp of their tip commit, MRU first.
///
/// Used by the UI to (a) stack badges in most-recently-updated order when several
/// refs point at the same commit and (b) sort the canvas edge draw order so the
/// most recent branch's lines paint on top.
///
/// Uses `git for-each-ref --sort=-committerdate` over `refs/heads`, `refs/remotes`,
/// and `refs/tags`. `committerdate` resolves to the underlying commit's date even
/// for lightweight tags, which matches the "tip last touched" semantics we want.
/// Refnames cannot contain spaces in git, so a single space is a safe delimiter
/// after the leading unix timestamp.
pub fn get_ref_mru(path: &str) -> Result<Vec<(String, i64)>, AppError> {
    let out = run_git(
        path,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(committerdate:unix) %(refname:short)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
        &[],
    )?;

    let mut result = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, ' ');
        let ts_str = match parts.next() {
            Some(s) => s,
            None => continue,
        };
        let name = match parts.next() {
            Some(s) => s.trim().to_string(),
            None => continue,
        };
        if name.is_empty() {
            continue;
        }
        let ts: i64 = ts_str.parse().unwrap_or(0);
        result.push((name, ts));
    }
    Ok(result)
}

/// Checkout a branch using git CLI subprocess.
pub fn checkout_branch(path: &str, name: &str) -> Result<(), AppError> {
    run_git(path, &["checkout", name], &[])?;
    Ok(())
}

/// Checkout a branch and reset it to match a remote ref.
/// Used for "Reset Local to Remote" when checking out a remote branch.
pub fn reset_branch_to_remote(path: &str, branch: &str, remote_ref: &str) -> Result<(), AppError> {
    run_git(path, &["checkout", branch], &[])?;
    run_git(path, &["reset", "--hard", remote_ref], &[])?;
    Ok(())
}

/// Create a new branch and check it out.
pub fn create_branch(path: &str, name: &str) -> Result<(), AppError> {
    run_git(path, &["checkout", "-b", name], &[])?;
    Ok(())
}

/// Clone a remote repository with progress streaming.
///
/// If the URL is HTTPS and a token is available for the host, credentials
/// are injected into the URL to avoid credential-helper prompts.
pub fn clone_repo<F: Fn(&str)>(
    url: &str,
    target_path: &str,
    on_progress: F,
    extra_env: &[(String, String)],
    token: Option<&str>,
) -> Result<String, AppError> {
    let mut args: Vec<String> = Vec::new();
    let mut env = extra_env.to_vec();

    let effective_url = if url.starts_with("https://") {
        if let Some(tok) = token {
            // Strip any existing user@ from the URL before injecting credentials
            // e.g. "https://user@bitbucket.org/..." → "https://bitbucket.org/..."
            let stripped = url.strip_prefix("https://").unwrap_or(url);
            let bare_url = if let Some(at_pos) = stripped.find('@') {
                let after_at = &stripped[at_pos + 1..];
                format!("https://{after_at}")
            } else {
                url.to_string()
            };
            let host = bare_url
                .strip_prefix("https://")
                .and_then(|s| s.split('/').next())
                .unwrap_or("");
            let username = forge::http_auth_username(host, tok);
            let authed_url = format!(
                "https://{username}:{tok}@{}",
                bare_url.strip_prefix("https://").unwrap_or(&bare_url)
            );
            args.extend(["-c", "credential.helper="].iter().map(|s| s.to_string()));
            env.push(("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()));
            env.push(("GCM_INTERACTIVE".to_string(), "never".to_string()));
            authed_url
        } else {
            url.to_string()
        }
    } else {
        url.to_string()
    };

    args.extend(["clone", "--progress"].iter().map(|s| s.to_string()));
    args.push(effective_url);
    args.push(target_path.to_string());

    let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let result = run_git_with_progress(".", &args_refs, &on_progress, &env);

    // Reset origin to the original URL so credentials aren't stored in .git/config.
    // git clone persists the full URL (including embedded user:token@) in .git/config.
    if result.is_ok() && token.is_some() {
        let _ = run_git(target_path, &["remote", "set-url", "origin", url], &[]);
    }

    result
}

/// Fetch all remotes with progress streaming.
///
/// When a forge token is stored for an HTTPS remote, credentials are
/// injected automatically so the user doesn't need a separate credential
/// helper. Profile env vars are applied for SSH key injection.
///
/// `sync_tags` makes local tags mirror the remote: an explicit tag refspec
/// (which, combined with `--prune`, *deletes* local-only tags) plus
/// `--tags --force` on the fallback path (which rewrites divergent ones).
/// The user-triggered fetch passes true; the background fetcher passes false,
/// because silently deleting a local tag every 5 minutes is not undoable.
pub fn fetch_all<F: Fn(&str)>(
    path: &str,
    on_progress: F,
    extra_env: &[(String, String)],
    profile_id: Option<&str>,
    sync_tags: bool,
) -> Result<String, AppError> {
    // Remote-name fetch used both as the no-token path and as the
    // credential-helper retry when an embedded token is rejected.
    let plain_args: &[&str] = if sync_tags {
        &[
            "fetch",
            "--all",
            "--prune",
            "--tags",
            "--force",
            "--progress",
        ]
    } else {
        &["fetch", "--all", "--prune", "--progress"]
    };

    // Only a successful run counts as "last fetched" — git truncates
    // FETCH_HEAD before it dials the remote, so its mtime can't tell us.
    let ok = |r: Result<String, AppError>| {
        if r.is_ok() {
            crate::background::mark_fetched(path);
        }
        r
    };

    if let Some(authed) = forge::authenticated_remote_url(path, profile_id) {
        let mut refspecs = vec!["fetch", &authed.url, "+refs/heads/*:refs/remotes/origin/*"];
        if sync_tags {
            refspecs.push("+refs/tags/*:refs/tags/*");
        }
        refspecs.extend(["--prune", "--progress"]);
        let args = authed.build_args(&refspecs);
        let env = authed.merge_env(extra_env);
        let r = run_git_with_progress(path, &args, &on_progress, &env);
        if r.is_ok() {
            return ok(r);
        }
        if is_credential_error(r.as_ref().unwrap_err()) {
            warn!("fetch with embedded token failed (credential/access error); retrying via system credential helper");
            return ok(run_git_with_progress(
                path,
                plain_args,
                &on_progress,
                extra_env,
            ));
        }
        r
    } else {
        ok(run_git_with_progress(
            path,
            plain_args,
            &on_progress,
            extra_env,
        ))
    }
}

/// Check whether a push/fetch failure is a credential or access error where
/// retrying without the embedded token (letting the system credential helper
/// handle auth) might succeed.  GitHub returns "Repository not found" for
/// permission errors on org repos when the PAT lacks org scope.
fn is_credential_error(err: &AppError) -> bool {
    let msg = match err {
        AppError::Git(msg) | AppError::Other(msg) => msg.to_lowercase(),
        _ => return false,
    };
    msg.contains("repository not found")
        || msg.contains("authentication failed")
        || msg.contains("could not read username")
        || msg.contains("permission denied")
        || msg.contains("invalid credentials")
        || msg.contains("could not resolve host")
}

/// Force push to remote (used after reset when local diverges from remote).
///
/// Includes a `-u` fallback for branches that have never been pushed,
/// mirroring the regular `push()` behaviour.
pub fn force_push<F: Fn(&str)>(
    path: &str,
    on_progress: F,
    extra_env: &[(String, String)],
    profile_id: Option<&str>,
) -> Result<String, AppError> {
    let authed = forge::authenticated_remote_url(path, profile_id);

    // Try normal force-push first
    let result = if let Some(ref a) = authed {
        // When pushing to a URL (not a named remote), bare --force-with-lease
        // can't find the remote-tracking ref automatically, causing "stale info"
        // errors. We resolve the expected SHA from the tracking ref and pass it
        // explicitly so the lease check works regardless of the remote spec.
        let lease_flag = explicit_lease_flag(path);
        let args = a.build_args(&["push", &a.url, &lease_flag, "--progress"]);
        let env = a.merge_env(extra_env);
        run_git_with_progress(path, &args, &on_progress, &env)
    } else {
        run_git_with_progress(
            path,
            &["push", "--force-with-lease", "--progress"],
            &on_progress,
            extra_env,
        )
    };

    if let Ok(ref output) = result {
        if authed.is_some() {
            fixup_remote_tracking_for_head(path);
        }
        return Ok(output.clone());
    }

    // Token doesn't have access (e.g. org repo) — retry via system credential helper
    if authed.is_some() && is_credential_error(result.as_ref().unwrap_err()) {
        warn!("force push with embedded token failed (credential/access error); retrying via system credential helper");
        let retry = run_git_with_progress(
            path,
            &["push", "--force-with-lease", "--progress"],
            &on_progress,
            extra_env,
        );
        if retry.is_ok() {
            return retry;
        }
        let repo = Repository::open(path)?;
        let head = repo.head()?;
        let branch_name = head.shorthand().unwrap_or("HEAD");
        return run_git_with_progress(
            path,
            &[
                "push",
                "-u",
                "origin",
                branch_name,
                "--force-with-lease",
                "--progress",
            ],
            &on_progress,
            extra_env,
        );
    }

    // Fallback: try with -u for branches that have no upstream yet
    let repo = Repository::open(path)?;
    let head = repo.head()?;
    let branch_name = head.shorthand().unwrap_or("HEAD");
    if has_upstream(&repo, branch_name) {
        return result;
    }
    if let Some(ref a) = authed {
        let lease_flag = explicit_lease_flag(path);
        let args = a.build_args(&["push", "-u", &a.url, branch_name, &lease_flag, "--progress"]);
        let env = a.merge_env(extra_env);
        let r = run_git_with_progress(path, &args, &on_progress, &env);
        if r.is_ok() {
            fixup_remote_tracking_for_head(path);
        }
        r
    } else {
        run_git_with_progress(
            path,
            &[
                "push",
                "-u",
                "origin",
                branch_name,
                "--force-with-lease",
                "--progress",
            ],
            &on_progress,
            extra_env,
        )
    }
}

/// Whether `branch` has an upstream configured. Push only retries with `-u`
/// when it doesn't — otherwise the failure is a real rejection (diverged,
/// hook, protected branch) and a retry would just repeat it.
fn has_upstream(repo: &Repository, branch: &str) -> bool {
    repo.config()
        .and_then(|c| c.get_string(&format!("branch.{branch}.merge")))
        .is_ok()
}

/// Build an explicit `--force-with-lease=<branch>:<sha>` flag.
///
/// When pushing to a raw URL instead of a named remote, git cannot
/// automatically look up the remote-tracking ref for the lease check.
/// We resolve `refs/remotes/origin/<branch>` ourselves and embed the
/// expected SHA so the server-side check works correctly.
///
/// Falls back to `--force` if no tracking ref exists (e.g. branch was
/// never pushed before).
fn explicit_lease_flag(path: &str) -> String {
    let repo = match Repository::open(path) {
        Ok(r) => r,
        Err(_) => return "--force".to_string(),
    };
    let head = match repo.head() {
        Ok(h) => h,
        Err(_) => return "--force".to_string(),
    };
    let branch_name = match head.shorthand() {
        Some(n) => n,
        None => return "--force".to_string(),
    };

    let tracking_ref = format!("refs/remotes/origin/{branch_name}");
    match run_git(path, &["rev-parse", &tracking_ref], &[]) {
        Ok(sha) => format!("--force-with-lease={branch_name}:{}", sha.trim()),
        // No tracking ref → branch was never pushed; plain --force is fine.
        Err(_) => "--force".to_string(),
    }
}

/// Pull from the current branch's upstream with progress streaming.
pub fn pull<F: Fn(&str)>(
    path: &str,
    on_progress: F,
    extra_env: &[(String, String)],
    profile_id: Option<&str>,
) -> Result<String, AppError> {
    // A pull talks to the remote too, so it counts as a fetch for the
    // "last fetched" label and the startup-fetch guard.
    let ok = |r: Result<String, AppError>| {
        if r.is_ok() {
            crate::background::mark_fetched(path);
        }
        r
    };

    if let Some(authed) = forge::authenticated_remote_url(path, profile_id) {
        let args = authed.build_args(&["pull", &authed.url, "--progress"]);
        let env = authed.merge_env(extra_env);
        let r = run_git_with_progress(path, &args, &on_progress, &env);
        if r.is_ok() {
            return ok(r);
        }
        if is_credential_error(r.as_ref().unwrap_err()) {
            warn!("pull with embedded token failed (credential/access error); retrying via system credential helper");
            return ok(run_git_with_progress(
                path,
                &["pull", "--progress"],
                &on_progress,
                extra_env,
            ));
        }
        r
    } else {
        ok(run_git_with_progress(
            path,
            &["pull", "--progress"],
            &on_progress,
            extra_env,
        ))
    }
}

/// Push to the current branch's upstream with progress streaming, setting upstream if needed.
pub fn push<F: Fn(&str)>(
    path: &str,
    on_progress: F,
    extra_env: &[(String, String)],
    profile_id: Option<&str>,
) -> Result<String, AppError> {
    let authed = forge::authenticated_remote_url(path, profile_id);

    // Try normal push first
    let result = if let Some(ref a) = authed {
        let args = a.build_args(&["push", &a.url, "--progress"]);
        let env = a.merge_env(extra_env);
        run_git_with_progress(path, &args, &on_progress, &env)
    } else {
        run_git_with_progress(path, &["push", "--progress"], &on_progress, extra_env)
    };

    if let Ok(ref output) = result {
        if authed.is_some() {
            fixup_remote_tracking_for_head(path);
        }
        return Ok(output.clone());
    }

    // Token doesn't have access (e.g. org repo) — retry via system credential helper
    if authed.is_some() && is_credential_error(result.as_ref().unwrap_err()) {
        warn!("push with embedded token failed (credential/access error); retrying via system credential helper");
        let retry = run_git_with_progress(path, &["push", "--progress"], &on_progress, extra_env);
        if retry.is_ok() {
            return retry;
        }
        let repo = Repository::open(path)?;
        let head = repo.head()?;
        let branch_name = head.shorthand().unwrap_or("HEAD");
        return run_git_with_progress(
            path,
            &["push", "-u", "origin", branch_name, "--progress"],
            &on_progress,
            extra_env,
        );
    }

    // If it failed, try with --set-upstream for new branches
    let repo = Repository::open(path)?;
    let head = repo.head()?;
    let branch_name = head.shorthand().unwrap_or("HEAD");
    if has_upstream(&repo, branch_name) {
        return result;
    }
    if let Some(ref a) = authed {
        let args = a.build_args(&["push", "-u", &a.url, branch_name, "--progress"]);
        let env = a.merge_env(extra_env);
        let r = run_git_with_progress(path, &args, &on_progress, &env);
        if r.is_ok() {
            fixup_remote_tracking_for_head(path);
        }
        r
    } else {
        run_git_with_progress(
            path,
            &["push", "-u", "origin", branch_name, "--progress"],
            &on_progress,
            extra_env,
        )
    }
}

// ── Post-push tracking fixup ─────────────────────────────────────────────────

/// Convenience wrapper: resolve the current HEAD branch name and run
/// [`fixup_remote_tracking`]. Silently swallows errors — the push itself
/// already succeeded, so a fixup failure should not surface to the user.
fn fixup_remote_tracking_for_head(path: &str) {
    let Ok(repo) = Repository::open(path) else {
        return;
    };
    let Ok(head) = repo.head() else { return };
    let Some(branch_name) = head.shorthand() else {
        return;
    };
    if let Err(e) = fixup_remote_tracking(path, branch_name) {
        warn!("post-push tracking fixup failed: {e}");
    }
}

/// After pushing via URL (not a named remote), git sets
/// `branch.<name>.remote` to the full URL instead of `"origin"` and does NOT
/// create the remote tracking ref (`refs/remotes/origin/<branch>`).
///
/// This function repairs both:
/// 1. Overwrites `branch.<name>.remote` → `"origin"`
///    (also removes the embedded PAT that would otherwise leak into `.git/config`)
/// 2. Ensures `branch.<name>.merge` → `refs/heads/<branch>`
/// 3. Creates/updates `refs/remotes/origin/<branch>` to match the local branch
///    tip so that `git2` `BranchType::Remote` iteration and `for-each-ref` both
///    see it.
///
/// This is a no-op when the upstream already points to `"origin"`.
fn fixup_remote_tracking(path: &str, branch_name: &str) -> Result<(), AppError> {
    // Step 1 — Check what branch.<name>.remote is currently set to.
    let current_remote = run_git(
        path,
        &["config", "--local", &format!("branch.{branch_name}.remote")],
        &[],
    );

    match current_remote {
        Ok(remote) => {
            let remote = remote.trim();
            if remote == "origin" {
                // Already correct — only need to ensure the tracking ref exists.
                ensure_tracking_ref(path, branch_name)?;
                return Ok(());
            }
            // remote is a URL (likely with embedded credentials) — fix it.
        }
        Err(_) => {
            // No upstream configured — nothing to fix.
            return Ok(());
        }
    }

    // Step 2 — Overwrite branch.<branch>.remote to "origin".
    run_git(
        path,
        &[
            "config",
            "--local",
            &format!("branch.{branch_name}.remote"),
            "origin",
        ],
        &[],
    )?;

    // Step 3 — Ensure branch.<branch>.merge is set correctly.
    let merge_ref = format!("refs/heads/{branch_name}");
    run_git(
        path,
        &[
            "config",
            "--local",
            &format!("branch.{branch_name}.merge"),
            &merge_ref,
        ],
        &[],
    )?;

    // Step 4 — Create/update the remote tracking ref.
    ensure_tracking_ref(path, branch_name)?;

    Ok(())
}

/// Point `refs/remotes/origin/<branch>` at the same commit as the local branch
/// tip. This is a purely local `update-ref` — no network access.
fn ensure_tracking_ref(path: &str, branch_name: &str) -> Result<(), AppError> {
    let sha = run_git(path, &["rev-parse", "HEAD"], &[])?;
    let sha = sha.trim();
    run_git(
        path,
        &[
            "update-ref",
            &format!("refs/remotes/origin/{branch_name}"),
            sha,
        ],
        &[],
    )?;
    Ok(())
}

// ── Hook failure detection ────────────────────────────────────────────────────

/// Capture `git diff --numstat` output and parse it into a path -> (adds, dels) map.
fn parse_numstat(path: &str, args: &[&str]) -> HashMap<String, (u32, u32)> {
    parse::numstat(&capture(path, args, &[]).unwrap_or_default())
}

/// Fill in line counts for untracked files.
///
/// `git diff --numstat` only walks the index, so untracked files always come
/// back with no counts — inconsistent with every other row in the changed-files
/// list. Count them from disk instead: a new file is all additions, which is
/// exactly what numstat reports once the file is staged. Binary files (NUL byte
/// in the first 8000 bytes, git's own test) stay `None`, matching numstat's
/// `-\t-`. Untracked *directories* from the `-unormal` fallback aren't files
/// and are skipped.
///
/// ponytail: re-reads untracked files on every status poll; add a cache keyed
/// on (mtime, len) if repos with many untracked files feel sluggish.
fn fill_untracked_stats(repo_path: &str, files: &mut [FileStatus]) {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    for file in files.iter_mut().filter(|f| f.status_type == "untracked") {
        let full = std::path::Path::new(repo_path).join(&file.path);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        if bytes.iter().take(8000).any(|&b| b == 0) {
            continue;
        }
        let mut lines = bytes.iter().filter(|&&b| b == b'\n').count();
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            lines += 1; // last line has no trailing newline, git counts it
        }
        file.additions = Some(lines as u32);
        file.deletions = Some(0);
    }
}

/// Get the working tree status (staged + unstaged + untracked files).
///
/// Uses `git status --porcelain=v1` CLI instead of git2-rs to avoid
/// false positives from CRLF/autocrlf handling on Windows.
pub fn get_status(path: &str) -> Result<Vec<FileStatus>, AppError> {
    let stdout_raw = capture_bytes(path, &["status", "--porcelain=v1", "-uall"], &[])
        .map_err(|e| AppError::Other(format!("git status failed: {e}")))?;
    if stdout_raw.len() > 512_000 {
        tracing::warn!(
            "git status -uall output is {}KB, falling back to -unormal",
            stdout_raw.len() / 1024
        );
        return get_status_fallback(path);
    }

    let text = String::from_utf8_lossy(&stdout_raw);
    tracing::debug!(
        "git status: {} bytes, {} lines",
        stdout_raw.len(),
        text.lines().count()
    );

    // Fast path: no changes at all → skip the 2 expensive `git diff --numstat`
    // subprocess spawns (~100ms saved on Windows). The poller hits this path
    // most of the time when the user isn't actively editing files.
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }

    // Get line stats for staged and unstaged changes
    let staged_stats = parse_numstat(path, &["diff", "--cached", "--numstat"]);
    let unstaged_stats = parse_numstat(path, &["diff", "--numstat"]);

    let mut files = parse::porcelain_status(&text, &staged_stats, &unstaged_stats);
    fill_untracked_stats(path, &mut files);
    Ok(files)
}

/// Fallback when `-uall` output exceeds the size threshold.
/// Uses `-unormal` which collapses untracked directories into a single entry.
fn get_status_fallback(path: &str) -> Result<Vec<FileStatus>, AppError> {
    let text = capture(path, &["status", "--porcelain=v1", "-unormal"], &[])
        .map_err(|e| AppError::Other(format!("git status -unormal failed: {e}")))?;
    let staged_stats = parse_numstat(path, &["diff", "--cached", "--numstat"]);
    let unstaged_stats = parse_numstat(path, &["diff", "--numstat"]);
    let mut files = parse::porcelain_status(&text, &staged_stats, &unstaged_stats);
    fill_untracked_stats(path, &mut files);
    Ok(files)
}

/// Get the diff for a specific file using git CLI (avoids git2-rs borrow issues).
pub fn get_file_diff(repo_path: &str, file_path: &str, staged: bool) -> Result<FileDiff, AppError> {
    let args = if staged {
        vec!["diff", "--cached", "--", file_path]
    } else {
        vec!["diff", "--", file_path]
    };

    let diff_text = capture(repo_path, &args, &[])
        .map_err(|e| AppError::Other(format!("Failed to run git diff: {e}")))?;

    // Untracked files won't show in git diff — read file content as all-added.
    // But only apply this fallback for genuinely untracked files; tracked files
    // can also produce empty diff output (e.g. working tree matches index).
    if diff_text.trim().is_empty() && !staged {
        let is_tracked = capture(
            repo_path,
            &["ls-files", "--error-unmatch", "--", file_path],
            &[],
        )
        .is_ok();

        if is_tracked {
            // File is in the index but has no unstaged changes — return empty diff
            return Ok(FileDiff {
                path: file_path.to_string(),
                hunks: vec![],
                is_binary: false,
                is_truncated: false,
                total_lines: 0,
            });
        }

        let abs_path = Path::new(repo_path).join(file_path);
        if abs_path.exists() {
            // Binary sniff must come before the size gate, else a large image
            // gets the "too large" stub instead of the image viewer.
            if looks_binary(&abs_path) {
                return Ok(FileDiff {
                    path: file_path.to_string(),
                    hunks: vec![],
                    is_binary: true,
                    is_truncated: false,
                    total_lines: 0,
                });
            }
            if let Ok(meta) = std::fs::metadata(&abs_path) {
                let size = meta.len();
                // Skip reading files > 1 MB — return truncated stub
                if size > 1_000_000 {
                    let estimated_lines = (size / 40) as u32; // rough estimate
                    return Ok(FileDiff {
                        path: file_path.to_string(),
                        hunks: vec![],
                        is_binary: false,
                        is_truncated: true,
                        total_lines: estimated_lines,
                    });
                }
            }
            match std::fs::read_to_string(&abs_path) {
                Ok(content) => {
                    let lines: Vec<DiffLine> = content
                        .lines()
                        .enumerate()
                        .map(|(i, l)| DiffLine {
                            origin: '+',
                            content: l.to_string(),
                            old_lineno: None,
                            new_lineno: Some(i as u32 + 1),
                        })
                        .collect();
                    if !lines.is_empty() {
                        return Ok(truncate_diff(FileDiff {
                            path: file_path.to_string(),
                            hunks: vec![DiffHunk {
                                header: format!("@@ -0,0 +1,{} @@", lines.len()),
                                old_start: 0,
                                old_lines: 0,
                                new_start: 1,
                                new_lines: lines.len() as u32,
                                lines,
                            }],
                            is_binary: false,
                            is_truncated: false,
                            total_lines: 0,
                        }));
                    }
                }
                Err(_) => {
                    return Ok(FileDiff {
                        path: file_path.to_string(),
                        hunks: vec![],
                        is_binary: true,
                        is_truncated: false,
                        total_lines: 0,
                    });
                }
            }
        }
    }

    if parse::has_binary_marker(&diff_text) {
        return Ok(FileDiff {
            path: file_path.to_string(),
            hunks: vec![],
            is_binary: true,
            is_truncated: false,
            total_lines: 0,
        });
    }

    Ok(truncate_diff(FileDiff {
        path: file_path.to_string(),
        hunks: parse::unified_diff(&diff_text),
        is_binary: false,
        is_truncated: false,
        total_lines: 0,
    }))
}

/// Discard changes in specific files (revert to HEAD state).
/// Handles tracked modified/deleted files via `git checkout`, and
/// untracked files via `git clean`.
/// Resolve a conflict by accepting our version of the file.
///
/// During rebase, git's ours/theirs are inverted from the user's perspective,
/// so we swap the checkout flag to match the UI's "ours" = user's branch.
pub fn resolve_ours(path: &str, file_path: &str) -> Result<(), AppError> {
    let flag = if conflict::is_rebase_in_progress(path) {
        "--theirs" // git's theirs = user's ours during rebase
    } else {
        "--ours"
    };
    run_git(path, &["checkout", flag, "--", file_path], &[])?;
    run_git(path, &["add", file_path], &[])?;
    Ok(())
}

/// Resolve a conflict by accepting their version of the file.
///
/// During rebase, git's ours/theirs are inverted from the user's perspective,
/// so we swap the checkout flag to match the UI's "theirs" = target branch.
pub fn resolve_theirs(path: &str, file_path: &str) -> Result<(), AppError> {
    let flag = if conflict::is_rebase_in_progress(path) {
        "--ours" // git's ours = user's theirs during rebase
    } else {
        "--theirs"
    };
    run_git(path, &["checkout", flag, "--", file_path], &[])?;
    run_git(path, &["add", file_path], &[])?;
    Ok(())
}

/// Discard changes to `files`. With `include_staged` false (discarding from the
/// Unstaged list) only the working tree is reverted — to the index — so staged
/// changes to the same file survive. With it true, the index is reset too and
/// the file goes back to HEAD.
pub fn discard_files(path: &str, files: &[String], include_staged: bool) -> Result<(), AppError> {
    let file_refs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
    if include_staged {
        let mut reset_args = vec!["reset", "HEAD", "--"];
        reset_args.extend(file_refs.clone());
        let _ = run_git(path, &reset_args, &[]);
    }

    // Restore tracked files from the index. Do this one file at a time: a single
    // `git checkout -- <a> <b>` aborts the WHOLE batch with a pathspec error if
    // any path is untracked (e.g. a mixed selection of modified + untracked
    // files), leaving the tracked modifications un-reverted. Per-file keeps an
    // untracked path from blocking the others.
    for file in &file_refs {
        let _ = run_git(path, &["checkout", "--", file], &[]);
    }

    // Clean untracked files (only affects untracked paths; tracked ones are ignored)
    let mut clean_args = vec!["clean", "-f", "--"];
    clean_args.extend(file_refs);
    let _ = run_git(path, &clean_args, &[]);

    Ok(())
}

/// Discard ALL changes — revert entire working tree to HEAD.
pub fn discard_all(path: &str) -> Result<(), AppError> {
    // Unstage everything. Path-limited so it writes no `reset: moving to HEAD`
    // reflog entry, which would pose as an auto-stash (autostash_switch_origin).
    let _ = run_git(path, &["reset", "-q", "--", "."], &[]);
    // Revert all tracked files
    run_git(path, &["checkout", "--", "."], &[])?;
    // Remove all untracked files
    run_git(path, &["clean", "-fd"], &[])?;
    Ok(())
}

/// Stage files using git CLI.
pub fn stage_files(path: &str, files: &[String]) -> Result<(), AppError> {
    let mut args = vec!["add", "--"];
    let file_refs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
    args.extend(file_refs);
    run_git(path, &args, &[])?;
    Ok(())
}

/// Unstage files using git CLI.
pub fn unstage_files(path: &str, files: &[String]) -> Result<(), AppError> {
    let mut args = vec!["reset", "HEAD", "--"];
    let file_refs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
    args.extend(file_refs);
    run_git(path, &args, &[])?;
    Ok(())
}

/// Stage a partial patch (hunk/line staging) using `git apply --cached`.
pub fn stage_patch(repo_path: &str, patch_text: &str) -> Result<(), AppError> {
    apply_patch_impl(repo_path, patch_text, false)
}

/// Unstage a partial patch using `git apply --cached --reverse`.
pub fn unstage_patch(repo_path: &str, patch_text: &str) -> Result<(), AppError> {
    apply_patch_impl(repo_path, patch_text, true)
}

fn apply_patch_impl(repo_path: &str, patch_text: &str, reverse: bool) -> Result<(), AppError> {
    let mut args = vec!["apply", "--cached", "--unidiff-zero"];
    if reverse {
        args.push("--reverse");
    }
    args.push("-");

    // Error passes through as-is: AppError::Git already renders as
    // "Git error: <git's stderr>", and the toast names the action.
    run_git_stdin(repo_path, &args, patch_text.as_bytes())?;
    Ok(())
}

/// Get the base, ours, and theirs versions of a conflicted file, with commit
/// hashes and branch names for display. Reconstruction (including the rebase
/// ours/theirs swap) lives in [`crate::git::conflict`].
pub fn get_conflict_contents(
    repo_path: &str,
    file_path: &str,
) -> Result<types::ConflictContents, AppError> {
    Ok(conflict::assemble(conflict::gather(repo_path, file_path)))
}

/// Resolve a conflict by writing custom content and staging the file.
pub fn resolve_conflict_with_content(
    repo_path: &str,
    file_path: &str,
    content: &str,
) -> Result<(), AppError> {
    let abs_path = std::path::Path::new(repo_path).join(file_path);
    std::fs::write(&abs_path, content)
        .map_err(|e| AppError::Other(format!("Failed to write resolved file: {e}")))?;
    run_git(repo_path, &["add", "--", file_path], &[])?;
    Ok(())
}

/// Create a commit using git CLI.
pub fn create_commit(
    path: &str,
    message: &str,
    amend: bool,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    if amend {
        run_git(path, &["commit", "--amend", "-m", message], extra_env)
    } else {
        run_git(path, &["commit", "-m", message], extra_env)
    }
}

/// One commit's metadata, read in a single batched `git log` call.
struct CommitMeta {
    sha: String,
    tree: String,
    parents: Vec<String>,
    author_name: String,
    author_email: String,
    author_date: String,
    committer_name: String,
    committer_email: String,
    committer_date: String,
    /// Raw message (`%B`) — subject and body, verbatim.
    message: String,
}

/// Field-separated commit metadata, read with `git log -z`.
///
/// Unit separators (`%x1f`) delimit fields; `-z` delimits commits with NUL,
/// which — unlike any printable separator — cannot appear in a commit message.
/// The message is the last field so a stray unit separator inside it is
/// harmless too.
const META_FORMAT: &str = "--format=%H%x1f%T%x1f%P%x1f%an%x1f%ae%x1f%aI%x1f%cn%x1f%ce%x1f%cI%x1f%B";

/// `log.showSignature=true` prepends `Good "git" signature for …` to every
/// record, which lands in the first field and quietly poisons the SHA.
const NO_SIGNATURE: &str = "--no-show-signature";

/// Read commit metadata, refusing anything that isn't valid UTF-8.
///
/// [`capture`] decodes lossily, which on legacy non-UTF-8 history (a Latin-1
/// message with no `encoding` header) would swap bytes for U+FFFD and bake that
/// into the rewritten commit. A history rewrite is byte-exact or it doesn't
/// happen.
fn capture_meta(path: &str, args: &[&str]) -> Result<String, AppError> {
    String::from_utf8(capture_bytes(path, args, &[])?).map_err(|_| {
        AppError::Other(
            "This commit's history contains non-UTF-8 text — rewording it would corrupt the message"
                .into(),
        )
    })
}

/// Parse `git log -z META_FORMAT` output.
///
/// Errors rather than skipping on a malformed record: this feeds a history
/// rewrite, where a silently dropped commit would splice the new chain back
/// onto the old one.
fn parse_commit_meta(raw: &str) -> Result<Vec<CommitMeta>, AppError> {
    raw.split('\0')
        .filter(|record| !record.is_empty())
        .map(|record| {
            let f: Vec<&str> = record.splitn(10, '\u{1f}').collect();
            if f.len() < 10 {
                return Err(AppError::Git(format!(
                    "Could not parse commit metadata: expected 10 fields, got {}",
                    f.len()
                )));
            }
            Ok(CommitMeta {
                sha: f[0].to_string(),
                tree: f[1].to_string(),
                parents: f[2].split_whitespace().map(String::from).collect(),
                author_name: f[3].to_string(),
                author_email: f[4].to_string(),
                author_date: f[5].to_string(),
                committer_name: f[6].to_string(),
                committer_email: f[7].to_string(),
                committer_date: f[8].to_string(),
                message: f[9].to_string(),
            })
        })
        .collect()
}

/// Env overrides pinning a rewritten commit's author to the original's.
///
/// `keep_committer` pins the committer too — used for the untouched descendants
/// so replaying them doesn't restamp half the graph with today's date. The
/// reworded commit itself takes the current identity as committer, which is what
/// `git rebase` does.
fn preserved_identity_env(
    base: &[(String, String)],
    m: &CommitMeta,
    keep_committer: bool,
) -> Vec<(String, String)> {
    // Appended after `base` so these win over any profile identity in it.
    let mut env = base.to_vec();
    env.push(("GIT_AUTHOR_NAME".into(), m.author_name.clone()));
    env.push(("GIT_AUTHOR_EMAIL".into(), m.author_email.clone()));
    env.push(("GIT_AUTHOR_DATE".into(), m.author_date.clone()));
    if keep_committer {
        env.push(("GIT_COMMITTER_NAME".into(), m.committer_name.clone()));
        env.push(("GIT_COMMITTER_EMAIL".into(), m.committer_email.clone()));
        env.push(("GIT_COMMITTER_DATE".into(), m.committer_date.clone()));
    }
    env
}

/// Write a commit object with `git commit-tree` and return its SHA.
///
/// `commit-tree` is plumbing: unlike `git commit` it ignores `commit.gpgsign`,
/// so signing has to be requested explicitly or every rewritten commit comes out
/// unsigned. When `-S` is passed and signing fails, so does this — better to
/// abort than to silently strip signatures off a whole run of commits.
fn write_commit(
    path: &str,
    tree: &str,
    parents: &[String],
    message: &str,
    sign: bool,
    env: &[(String, String)],
) -> Result<String, AppError> {
    let mut args: Vec<String> = vec!["commit-tree".into(), tree.into()];
    for p in parents {
        args.push("-p".into());
        args.push(p.clone());
    }
    if sign {
        args.push("-S".into());
    }
    args.push("-m".into());
    args.push(message.into());
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

    let new_sha = capture(path, &arg_refs, env)
        .map_err(|e| AppError::Git(format!("commit-tree failed: {e}")))?;
    let new_sha = new_sha.trim().to_string();
    if new_sha.is_empty() {
        return Err(AppError::Git("commit-tree returned empty SHA".into()));
    }
    Ok(new_sha)
}

/// Resolve a commit-ish to a full SHA.
fn resolve_commit(path: &str, commit_id: &str) -> Result<String, AppError> {
    Ok(capture(
        path,
        &["rev-parse", &format!("{commit_id}^{{commit}}")],
        &[],
    )
    .map_err(|_| AppError::Other(format!("Not a commit: {commit_id}")))?
    .trim()
    .to_string())
}

/// Why `target` can't be reworded, or `None` if it can.
///
/// Shared by [`reword_impact`] and [`reword_commit`] so the dialog's precheck
/// and the operation itself can never disagree.
fn reword_blocker(path: &str, target: &str) -> Result<Option<String>, AppError> {
    if let Some(op) = sequencer_in_progress(path) {
        return Ok(Some(format!(
            "Cannot reword while a {op} is in progress — finish or abort it first"
        )));
    }

    // Everything from the target up to HEAD gets rewritten and HEAD is the only
    // ref we move, so the target has to be an ancestor of it.
    if capture(path, &["merge-base", "--is-ancestor", target, "HEAD"], &[]).is_err() {
        return Ok(Some(
            "That commit is not on the current branch — check out a branch that contains it first"
                .into(),
        ));
    }

    // No merges in the range means the commits to replay form a single chain,
    // so each one's parent is simply the commit we rewrote before it.
    if !capture(
        path,
        &["rev-list", "--merges", &format!("{target}..HEAD")],
        &[],
    )?
    .trim()
    .is_empty()
    {
        return Ok(Some(
            "Can't reword this commit — a merge commit comes after it".into(),
        ));
    }

    Ok(None)
}

/// What rewording a commit would cost, for the confirmation dialog.
///
/// Runs the same guards as [`reword_commit`], so a blocker shows up before the
/// user types a message rather than after.
pub fn reword_impact(path: &str, commit_id: &str) -> Result<RewordImpact, AppError> {
    let target = resolve_commit(path, commit_id)?;
    let blocker = reword_blocker(path, &target)?;

    // Every ref whose history includes the target: the current branch is the one
    // we move, and any other keeps pointing at the commits we're replacing.
    let refs = capture(
        path,
        &[
            "for-each-ref",
            "--contains",
            &target,
            "--format=%(refname)",
            "refs/heads",
            "refs/tags",
            "refs/remotes",
        ],
        &[],
    )?;
    let head_ref = capture(path, &["symbolic-ref", "-q", "HEAD"], &[])
        .unwrap_or_default()
        .trim()
        .to_string();

    let mut pushed_to = Vec::new();
    let mut stranded_refs = Vec::new();
    for name in refs.lines().map(str::trim).filter(|n| !n.is_empty()) {
        if let Some(short) = name.strip_prefix("refs/remotes/") {
            if !short.ends_with("/HEAD") {
                pushed_to.push(short.to_string());
            }
        } else if name != head_ref {
            let short = name
                .strip_prefix("refs/heads/")
                .or_else(|| name.strip_prefix("refs/tags/"))
                .unwrap_or(name);
            stranded_refs.push(short.to_string());
        }
    }

    // The target plus everything replayed on top of it.
    let commit_count = if blocker.is_some() {
        0
    } else {
        1 + capture(
            path,
            &["rev-list", "--count", &format!("{target}..HEAD")],
            &[],
        )?
        .trim()
        .parse::<u32>()
        .unwrap_or(0)
    };

    Ok(RewordImpact {
        blocker,
        commit_count,
        pushed_to,
        stranded_refs,
    })
}

/// Reword any commit on the current branch, without a rebase.
///
/// Rewrites the target with `git commit-tree` (same tree, new message), then
/// replays every descendant up to HEAD with only its parent pointer changed —
/// same trees, so nothing can conflict and the index and working tree are never
/// touched. Finishes with one compare-and-swap `update-ref`.
///
/// Returns the reworded commit's new SHA (not the new branch tip), so callers
/// can follow a selection to its replacement.
pub fn reword_commit(
    path: &str,
    commit_id: &str,
    message: &str,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    if message.trim().is_empty() {
        return Err(AppError::Other("Commit message cannot be empty".into()));
    }

    let target = resolve_commit(path, commit_id)?;
    if let Some(blocker) = reword_blocker(path, &target)? {
        return Err(AppError::Other(blocker));
    }
    let old_tip = capture(path, &["rev-parse", "HEAD"], &[])?
        .trim()
        .to_string();

    let range = format!("{target}..HEAD");
    let target_meta = parse_commit_meta(&capture_meta(
        path,
        &["log", "-1", "-z", NO_SIGNATURE, META_FORMAT, &target],
    )?)?
    .into_iter()
    .next()
    .ok_or_else(|| AppError::Other("Could not read commit metadata".into()))?;
    let descendants = parse_commit_meta(&capture_meta(
        path,
        &["log", "--reverse", "-z", NO_SIGNATURE, META_FORMAT, &range],
    )?)?;

    // `commit-tree` is plumbing and won't consult `commit.gpgsign` on its own.
    let sign = capture(path, &["config", "--bool", "--get", "commit.gpgsign"], &[])
        .unwrap_or_default()
        .trim()
        == "true";

    let reworded_sha = write_commit(
        path,
        &target_meta.tree,
        &target_meta.parents,
        message,
        sign,
        &preserved_identity_env(extra_env, &target_meta, false),
    )?;
    let mut new_tip = reworded_sha.clone();
    let mut rewritten: HashMap<String, String> = HashMap::new();
    rewritten.insert(target, reworded_sha.clone());

    // ponytail: one `commit-tree` subprocess per replayed commit (~18ms each).
    // Fine for the usual handful; if rewording deep history gets common, build
    // the commit objects and pipe them through a single `git hash-object`.
    for m in &descendants {
        let parents: Vec<String> = m
            .parents
            .iter()
            .map(|p| {
                // The range is merge-free, so every parent here is a commit we
                // just rewrote. A miss would mean silently grafting the new
                // chain back onto the old commits.
                rewritten.get(p).cloned().ok_or_else(|| {
                    AppError::Git(format!("Replay lost track of parent {p} of {}", m.sha))
                })
            })
            .collect::<Result<_, _>>()?;
        new_tip = write_commit(
            path,
            &m.tree,
            &parents,
            &m.message,
            sign,
            &preserved_identity_env(extra_env, m, true),
        )?;
        rewritten.insert(m.sha.clone(), new_tip.clone());
    }

    // Passing the old tip makes this a compare-and-swap: it fails rather than
    // clobbering if anything moved HEAD while we were rewriting.
    let subject = message.lines().next().unwrap_or("").trim();
    run_git(
        path,
        &[
            "update-ref",
            "-m",
            &format!("reword: {subject}"),
            "HEAD",
            &new_tip,
            &old_tip,
        ],
        &[],
    )?;

    Ok(reworded_sha)
}

/// Get the list of files changed in a specific commit.
pub fn get_commit_files(repo_path: &str, commit_id: &str) -> Result<Vec<FileStatus>, AppError> {
    // Run both git commands concurrently — each spawns a subprocess, so
    // overlapping them cuts wall time roughly in half on large commits.
    let path2 = repo_path.to_owned();
    let id2 = commit_id.to_owned();
    let numstat_handle = std::thread::spawn(move || {
        parse_numstat(
            &path2,
            &[
                "diff-tree",
                "--root",
                "--no-commit-id",
                "-r",
                "--numstat",
                &id2,
            ],
        )
    });

    let text = capture(
        repo_path,
        &[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "-r",
            "--name-status",
            commit_id,
        ],
        &[],
    )
    .map_err(|e| AppError::Other(format!("Failed to run git: {e}")))?;

    let numstat = numstat_handle.join().unwrap_or_default();

    Ok(parse::name_status(&text, &numstat))
}

/// Get the diff for a specific file in a historical commit.
pub fn get_commit_file_diff(
    repo_path: &str,
    commit_id: &str,
    file_path: &str,
) -> Result<FileDiff, AppError> {
    // Root commits have no `commit^`, so git exits non-zero — diff against the
    // empty tree via `diff-tree --root` instead.
    let diff_text = capture(
        repo_path,
        &["diff", &format!("{commit_id}^"), commit_id, "--", file_path],
        &[],
    )
    .or_else(|_| {
        capture(
            repo_path,
            &[
                "diff-tree",
                "--root",
                "--no-commit-id",
                "-p",
                commit_id,
                "--",
                file_path,
            ],
            &[],
        )
    })
    .unwrap_or_default();

    if parse::has_binary_marker(&diff_text) {
        return Ok(FileDiff {
            path: file_path.to_string(),
            hunks: vec![],
            is_binary: true,
            is_truncated: false,
            total_lines: 0,
        });
    }

    Ok(truncate_diff(FileDiff {
        path: file_path.to_string(),
        hunks: parse::unified_diff(&diff_text),
        is_binary: false,
        is_truncated: false,
        total_lines: 0,
    }))
}

/// A tracked file's staged and unstaged changes as one diff from `base` (a
/// commit or tree id) to the working tree. Untracked files aren't in it: use
/// [`get_file_diff`] for those.
pub fn get_worktree_file_diff(
    repo_path: &str,
    base: &str,
    file_path: &str,
) -> Result<FileDiff, AppError> {
    let diff_text = capture(repo_path, &["diff", base, "--", file_path], &[])
        .map_err(|e| AppError::Other(format!("Failed to run git diff: {e}")))?;
    Ok(truncate_diff(FileDiff {
        path: file_path.to_string(),
        is_binary: parse::has_binary_marker(&diff_text),
        hunks: parse::unified_diff(&diff_text),
        is_truncated: false,
        total_lines: 0,
    }))
}

/// List all stashes with commit and parent IDs.
pub fn list_stashes(path: &str) -> Result<Vec<StashInfo>, AppError> {
    // Use --format to get: <stash_hash>\t<parent_hash>\t<refname>\t<message>
    let text = capture(
        path,
        &["stash", "list", "--format=%H%x09%P%x09%gd%x09%gs"],
        &[],
    )
    .map_err(|e| AppError::Other(format!("Failed to run git: {e}")))?;
    let mut stashes = Vec::new();

    for (idx, line) in text.lines().enumerate() {
        let parts: Vec<&str> = line.splitn(4, '\t').collect();
        if parts.len() >= 4 {
            let commit_id = parts[0].to_string();
            // Parent field may contain multiple parents separated by spaces; take the first
            let parent_commit_id = parts[1].split_whitespace().next().unwrap_or("").to_string();
            let message = parts[3].to_string();
            stashes.push(StashInfo {
                index: idx,
                message,
                commit_id,
                parent_commit_id,
            });
        }
    }

    Ok(stashes)
}

/// Pre-flight check: verify every dirty file is readable/writable before stashing.
/// Returns `Ok(())` if all files are accessible, or an error naming the locked files.
fn preflight_check_files(path: &str) -> Result<(), AppError> {
    // If status can't be determined, skip the check rather than block the stash.
    let text = match capture(path, &["status", "--porcelain=v1", "-uall"], &[]) {
        Ok(text) => text,
        Err(_) => return Ok(()),
    };
    let mut locked = Vec::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        let file = line[3..].trim();
        // Skip deleted files and renames (only the destination part matters)
        let file = if let Some((_old, new)) = file.split_once(" -> ") {
            new
        } else {
            file
        };
        let full = std::path::Path::new(path).join(file);
        if !full.exists() {
            continue; // deleted file, nothing to check
        }
        if full.is_dir() {
            continue;
        }
        // Try opening for read+write — this catches OS locks and permission issues
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&full)
        {
            Ok(_) => {}
            Err(_) => {
                // For untracked files, read-only is acceptable (git stash just deletes them)
                if std::fs::File::open(&full).is_err() {
                    locked.push(file.to_string());
                }
            }
        }
    }

    if locked.is_empty() {
        Ok(())
    } else {
        Err(AppError::Other(format!(
            "Cannot stash: {} locked or inaccessible by another process:\n{}",
            if locked.len() == 1 {
                "file is"
            } else {
                "files are"
            },
            locked.join("\n")
        )))
    }
}

/// Stash current changes (including untracked files).
pub fn stash_push(
    path: &str,
    message: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    // Fail fast if any file is locked — before git modifies the working tree.
    preflight_check_files(path)?;

    let mut args = vec!["stash", "push", "-u"];
    if let Some(msg) = message {
        args.push("-m");
        args.push(msg);
    }

    run_git(path, &args, extra_env)
}

/// Pop a stash entry (apply and remove from stash list).
pub fn stash_pop(path: &str, index: usize) -> Result<String, AppError> {
    run_stash_apply(path, "pop", index)
}

/// Apply a stash entry without removing it from the stash list.
pub fn stash_apply(path: &str, index: usize) -> Result<String, AppError> {
    run_stash_apply(path, "apply", index)
}

/// A conflicting stash apply leaves conflict markers but no sequencer state
/// (nothing to continue/abort) and git keeps the entry. Its report is a full
/// `git status` dump, so replace it with what the user needs to know.
fn run_stash_apply(path: &str, sub: &str, index: usize) -> Result<String, AppError> {
    let stash_ref = format!("stash@{{{index}}}");
    run_git(path, &["stash", sub, &stash_ref], &[]).map_err(|e| match e {
        AppError::Git(msg) if msg.contains("CONFLICT") => AppError::Git(if sub == "pop" {
            format!("Stash applied with conflicts. Resolve them, then drop {stash_ref} (it was kept).")
        } else {
            "Stash applied with conflicts. Resolve them in the file list.".to_string()
        }),
        e => e,
    })
}

/// Drop a stash entry without applying.
pub fn stash_drop(path: &str, index: usize) -> Result<String, AppError> {
    let stash_ref = format!("stash@{{{index}}}");
    run_git(path, &["stash", "drop", &stash_ref], &[])
}

/// Get the list of files changed in a stash entry.
pub fn get_stash_files(path: &str, index: usize) -> Result<Vec<FileStatus>, AppError> {
    let stash_ref = format!("stash@{{{index}}}");

    // `-u` (--include-untracked) is essential: without it, `git stash show`
    // omits untracked files entirely. A stash made with `git stash push -u`
    // stores untracked files in a separate `^3` parent, so a stash whose
    // changes are all-new files would otherwise report zero files here and the
    // detail panel would show only the description. The flag is harmless on
    // stashes with no untracked component.
    let text = capture(
        path,
        &["stash", "show", "-u", "--name-status", &stash_ref],
        &[],
    )
    .unwrap_or_default();

    let numstat = parse_numstat(path, &["stash", "show", "-u", "--numstat", &stash_ref]);

    Ok(parse::name_status(&text, &numstat))
}

/// List all tags with their commit SHAs and messages.
pub fn list_tags(path: &str) -> Result<Vec<TagInfo>, AppError> {
    let text = capture(
        path,
        &[
            "tag",
            "-l",
            "--sort=-creatordate",
            // *objectname = dereferenced commit (annotated tags), objectname = tag/commit SHA
            "--format=%(refname:short)\t%(*objectname:short)\t%(objectname:short)\t%(contents:subject)",
        ],
        &[],
    )
    .map_err(|e| AppError::Other(format!("Failed to run git: {e}")))?;
    let mut tags = Vec::new();

    for line in text.lines() {
        let parts: Vec<&str> = line.splitn(4, '\t').collect();
        if parts.is_empty() || parts[0].is_empty() {
            continue;
        }

        let name = parts[0].to_string();
        // For annotated tags: *objectname (deref) is the commit, objectname is the tag object
        // For lightweight tags: *objectname is empty, objectname is the commit
        let deref_sha = parts.get(1).unwrap_or(&"");
        let obj_sha = parts.get(2).unwrap_or(&"");
        let commit_id = if deref_sha.is_empty() {
            obj_sha.to_string()
        } else {
            deref_sha.to_string()
        };
        let message = parts
            .get(3)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        tags.push(TagInfo {
            name,
            commit_id,
            message,
        });
    }

    Ok(tags)
}

/// Create a tag (annotated if message provided, lightweight otherwise).
pub fn create_tag(
    path: &str,
    name: &str,
    commit: Option<&str>,
    message: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    let mut args = vec!["tag"];
    if let Some(msg) = message {
        args.push("-a");
        args.push(name);
        args.push("-m");
        args.push(msg);
    } else {
        args.push(name);
    }
    if let Some(c) = commit {
        args.push(c);
    }
    run_git(path, &args, extra_env)
}

/// Delete a local tag.
pub fn delete_tag(path: &str, name: &str) -> Result<String, AppError> {
    run_git(path, &["tag", "-d", name], &[])
}

/// Push a tag to the remote.
pub fn push_tag(
    path: &str,
    name: &str,
    extra_env: &[(String, String)],
    profile_id: Option<&str>,
) -> Result<String, AppError> {
    if let Some(authed) = forge::authenticated_remote_url(path, profile_id) {
        let args = authed.build_args(&["push", &authed.url, name]);
        let env = authed.merge_env(extra_env);
        run_git(path, &args, &env)
    } else {
        run_git(path, &["push", "origin", name], extra_env)
    }
}

/// Get the diff for a specific file in a stash entry.
pub fn get_stash_file_diff(
    repo_path: &str,
    index: usize,
    file_path: &str,
) -> Result<FileDiff, AppError> {
    let stash_ref = format!("stash@{{{index}}}");
    let mut diff_text = capture(
        repo_path,
        &[
            "diff",
            &format!("{stash_ref}^"),
            &stash_ref,
            "--",
            file_path,
        ],
        &[],
    )
    .unwrap_or_default();

    // Untracked files live in the stash's `^3` parent, not in the main stash
    // commit, so the diff above is empty for them. Fall back to diffing the base
    // against the untracked tree, which renders the file as a fresh addition.
    // `^3` only exists for stashes created with `-u`; if it's absent the diff
    // errors out and we keep the (empty) original result.
    if diff_text.is_empty() {
        if let Ok(untracked) = capture(
            repo_path,
            &[
                "diff",
                &format!("{stash_ref}^"),
                &format!("{stash_ref}^3"),
                "--",
                file_path,
            ],
            &[],
        ) {
            diff_text = untracked;
        }
    }

    if parse::has_binary_marker(&diff_text) {
        return Ok(FileDiff {
            path: file_path.to_string(),
            hunks: vec![],
            is_binary: true,
            is_truncated: false,
            total_lines: 0,
        });
    }

    Ok(truncate_diff(FileDiff {
        path: file_path.to_string(),
        hunks: parse::unified_diff(&diff_text),
        is_binary: false,
        is_truncated: false,
        total_lines: 0,
    }))
}

/// Read the full file content as lines for context expansion in diffs.
///
/// - `rev = None` → read from working directory (disk)
/// - `rev = Some("")` → read from the git index (staged version)
/// - `rev = Some("abc123")` → read from a specific commit/ref via `git show`
pub fn get_file_blob(
    repo_path: &str,
    file_path: &str,
    rev: Option<&str>,
) -> Result<Vec<String>, AppError> {
    match rev {
        None => {
            let abs = Path::new(repo_path).join(file_path);
            let content = std::fs::read_to_string(&abs)
                .map_err(|e| AppError::Other(format!("Failed to read file: {e}")))?;
            Ok(content.lines().map(String::from).collect())
        }
        Some(r) => {
            let spec = if r.is_empty() {
                format!(":{file_path}")
            } else {
                format!("{r}:{file_path}")
            };
            let content = capture(repo_path, &["show", &spec], &[])
                .map_err(|e| AppError::Other(format!("git show failed: {e}")))?;
            Ok(content.lines().map(String::from).collect())
        }
    }
}

/// Read a file as raw bytes and return base64-encoded content.
///
/// - `rev = None`       → read from working directory (disk)
/// - `rev = Some("")`   → read from the git index (staged version)
/// - `rev = Some("ab")` → read from a specific commit/ref via `git show`
///
/// Returns `None` when the file does not exist at the given revision.
pub fn get_binary_blob_base64(
    repo_path: &str,
    file_path: &str,
    rev: Option<&str>,
) -> Result<Option<String>, AppError> {
    use base64::Engine;

    Ok(read_file_bytes(repo_path, file_path, rev)
        .map(|raw| base64::engine::general_purpose::STANDARD.encode(raw)))
}

/// Raw bytes of `file_path` at `rev` (same `rev` convention as
/// [`get_binary_blob_base64`]); `None` when the file doesn't exist there.
fn read_file_bytes(repo_path: &str, file_path: &str, rev: Option<&str>) -> Option<Vec<u8>> {
    match rev {
        None => std::fs::read(Path::new(repo_path).join(file_path)).ok(),
        Some(r) => {
            let spec = if r.is_empty() {
                format!(":{file_path}")
            } else {
                format!("{r}:{file_path}")
            };
            capture_bytes(repo_path, &["show", &spec], &[]).ok()
        }
    }
}

/// Object-level diff of a Unity text asset between two revisions (same `rev`
/// convention as [`get_binary_blob_base64`]). A missing side counts as empty,
/// so added/deleted files list every object.
pub fn get_unity_diff(
    repo_path: &str,
    file_path: &str,
    old_rev: Option<&str>,
    new_rev: Option<&str>,
) -> Result<Vec<unity_yaml::ObjectChange>, AppError> {
    let read = |rev| {
        read_file_bytes(repo_path, file_path, rev)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    let (old, new) = (read(old_rev), read(new_rev));
    if !unity_yaml::is_unity_yaml(&old) && !unity_yaml::is_unity_yaml(&new) {
        return Err(AppError::Other(
            "Not a Unity text-serialized asset (binary serialization or LFS pointer?)".into(),
        ));
    }
    let assets = unity_yaml::AssetIndex::cached(Path::new(repo_path));
    Ok(unity_yaml::diff(&old, &new, &assets))
}

/// Get the last undoable action from the reflog.
pub fn get_undo_action(path: &str) -> Result<UndoAction, AppError> {
    // Mid-operation the top reflog entry is the operation's own start marker
    // ("rebase (start): checkout main"), which classifies as undoable and would
    // reset HEAD out from under the sequencer. Abort is the only correct exit.
    if let Some(op) = sequencer_in_progress(path) {
        return Ok(UndoAction {
            description: format!("Cannot undo during {op} — abort it instead"),
            can_undo: false,
        });
    }

    let text = capture(path, &["reflog", "--format=%H %gs", "-n", "2"], &[]).unwrap_or_default();
    let lines: Vec<&str> = text.trim().lines().collect();

    let Some(line) = lines.first() else {
        return Ok(UndoAction {
            description: "Nothing to undo".to_string(),
            can_undo: false,
        });
    };

    if let Some(from) = autostash_switch_origin(path, &lines) {
        return Ok(if worktree_is_dirty(path) {
            UndoAction {
                description: AUTOSTASH_UNDO_DIRTY.to_string(),
                can_undo: false,
            }
        } else {
            UndoAction {
                description: format!("Undo checkout → back to {from} and restore stashed changes"),
                can_undo: true,
            }
        });
    }

    let action = line.split_once(' ').map(|(_, desc)| desc).unwrap_or(line);
    let (can_undo, description) = classify_reflog_action(action);

    Ok(UndoAction {
        description,
        can_undo,
    })
}

/// Stash message the frontend's auto-stash switch uses (`autostashSwitch` in
/// repo-store.ts), followed by the checkout target.
const AUTOSTASH_MARKER: &str = "prefetch-autostash → ";

/// Undoing an auto-stash switch over new WIP would carry it back and mix it
/// with the popped stash. No suggested fix: committing or stashing it adds a
/// reflog entry, which ends the combined undo anyway.
const AUTOSTASH_UNDO_DIRTY: &str =
    "Can't undo checkout: uncommitted changes would mix with the stashed ones";

/// If the top reflog entry is the checkout half of an auto-stash switch, return
/// the branch (or sha) it left. Matches when the checkout directly follows the
/// stash's own `reset: moving to HEAD` entry, stash@{0} was taken on that
/// commit, and its message names this checkout's target. Anything in between
/// (another switch, a commit) breaks the chain and undo falls back to a plain
/// checkout undo.
fn autostash_switch_origin(path: &str, reflog: &[&str]) -> Option<String> {
    let [top, prev, ..] = reflog else {
        return None;
    };
    let (_, action) = top.split_once(' ')?;
    let (from, to) = action
        .strip_prefix("checkout: moving from ")?
        .split_once(" to ")?;
    let (prev_sha, prev_action) = prev.split_once(' ')?;
    if prev_action != "reset: moving to HEAD" {
        return None;
    }
    // Line 1: parents (first = the commit stashed on). Line 2: subject.
    let stash = capture(path, &["log", "-1", "--format=%P%n%s", "stash@{0}"], &[]).ok()?;
    let (parents, subject) = stash.trim().split_once('\n')?;
    (parents.split(' ').next() == Some(prev_sha)
        && subject.ends_with(&format!("{AUTOSTASH_MARKER}{to}")))
    .then(|| from.to_string())
}

fn worktree_is_dirty(path: &str) -> bool {
    capture(path, &["status", "--porcelain"], &[])
        .map(|s| !s.trim().is_empty())
        .unwrap_or(true)
}

/// Classify a reflog action string and return (can_undo, human_description).
fn classify_reflog_action(action: &str) -> (bool, String) {
    let action_lower = action.to_lowercase();

    if action == "reset: moving to HEAD" {
        // Written by `git stash push` (and plain `git reset`): HEAD didn't move,
        // and "undoing" it with reset --hard would only destroy the worktree.
        (false, "Nothing to undo".to_string())
    } else if action_lower.starts_with("checkout: moving from") {
        let desc = if let Some(rest) = action.strip_prefix("checkout: moving from ") {
            let parts: Vec<&str> = rest.split(" to ").collect();
            if parts.len() == 2 {
                format!("Undo checkout → back to {}", parts[0])
            } else {
                "Undo checkout".to_string()
            }
        } else {
            "Undo checkout".to_string()
        };
        (true, desc)
    } else if action_lower.starts_with("commit") && !action_lower.starts_with("commit (initial)") {
        let msg = action.split(": ").nth(1).unwrap_or("").trim();
        let desc = if msg.is_empty() {
            "Undo last commit".to_string()
        } else {
            format!("Undo commit: {msg}")
        };
        (true, desc)
    } else if action_lower.starts_with("merge")
        || action_lower.starts_with("rebase")
        || action_lower.starts_with("pull")
        || action_lower.starts_with("reset")
        || action_lower.starts_with("reword")
    {
        (true, format!("Undo {action}"))
    } else {
        (false, format!("Cannot undo: {action}"))
    }
}

/// Execute an undo by reading the reflog and performing the inverse operation.
pub fn undo_last(path: &str, extra_env: &[(String, String)]) -> Result<String, AppError> {
    // See get_undo_action: a reset here silently strands the sequencer, and the
    // subsequent `--continue` reports success while leaving the branch unrebased.
    if let Some(op) = sequencer_in_progress(path) {
        return Err(AppError::Other(format!(
            "Cannot undo while a {op} is in progress — resolve and continue, or abort it first"
        )));
    }

    let text = capture(path, &["reflog", "--format=%H %gs", "-n", "2"], &[]).unwrap_or_default();
    let lines: Vec<&str> = text.trim().lines().collect();

    if lines.is_empty() {
        return Err(AppError::Other(
            "Nothing to undo — reflog is empty".to_string(),
        ));
    }

    if let Some(from) = autostash_switch_origin(path, &lines) {
        if worktree_is_dirty(path) {
            return Err(AppError::Other(AUTOSTASH_UNDO_DIRTY.to_string()));
        }
        run_git(path, &["checkout", &from], &[])?;
        return stash_pop(path, 0);
    }

    let current_line = lines[0];
    let action = current_line
        .split_once(' ')
        .map(|(_, desc)| desc)
        .unwrap_or("");
    // The reflog may have moved since the UI asked get_undo_action.
    let (can_undo, description) = classify_reflog_action(action);
    if !can_undo {
        return Err(AppError::Other(description));
    }
    let action_lower = action.to_lowercase();

    if action_lower.starts_with("checkout: moving from") {
        if let Some(rest) = action.strip_prefix("checkout: moving from ") {
            let parts: Vec<&str> = rest.split(" to ").collect();
            if !parts.is_empty() {
                return run_git(path, &["checkout", parts[0]], &[]);
            }
        }
        Err(AppError::Other(
            "Could not parse checkout reflog entry".to_string(),
        ))
    } else if action_lower.starts_with("commit") && !action_lower.starts_with("commit (initial)") {
        // Soft reset keeps changes staged
        run_git(path, &["reset", "--soft", "HEAD~1"], extra_env)
    } else if action_lower.starts_with("reword") {
        // A reword leaves every tree identical, so a hard reset here would be
        // wrong: it would discard uncommitted work for no reason.
        let prev_sha = lines
            .get(1)
            .and_then(|l| l.split_once(' '))
            .map(|(sha, _)| sha)
            .filter(|sha| !sha.is_empty())
            .ok_or_else(|| {
                AppError::Other("Could not determine previous state from reflog".to_string())
            })?;
        run_git(path, &["reset", "--soft", prev_sha], extra_env)
    } else if action_lower.starts_with("merge")
        || action_lower.starts_with("rebase")
        || action_lower.starts_with("pull")
    {
        if lines.len() >= 2 {
            let prev_sha = lines[1].split_once(' ').map(|(sha, _)| sha).unwrap_or("");
            if !prev_sha.is_empty() {
                return run_git(path, &["reset", "--hard", prev_sha], extra_env);
            }
        }
        Err(AppError::Other(
            "Could not determine previous state from reflog".to_string(),
        ))
    } else if action_lower.starts_with("reset") {
        if lines.len() >= 2 {
            let prev_sha = lines[1].split_once(' ').map(|(sha, _)| sha).unwrap_or("");
            if !prev_sha.is_empty() {
                return run_git(path, &["reset", "--hard", prev_sha], extra_env);
            }
        }
        Err(AppError::Other(
            "Could not determine previous state from reflog".to_string(),
        ))
    } else {
        Err(AppError::Other(format!("Cannot undo: {action}")))
    }
}

/// Reset the current branch to a specific commit.
/// `mode` should be "--soft" or "--hard".
pub fn reset_to_commit(path: &str, commit_id: &str, mode: &str) -> Result<String, AppError> {
    run_git(path, &["reset", mode, commit_id], &[])
}

/// Cherry-pick a commit onto the current branch.
pub fn cherry_pick(
    path: &str,
    commit_id: &str,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    run_git(path, &["cherry-pick", commit_id], extra_env)
}

/// Rebase the current branch onto a target branch (non-interactive).
///
/// When HEAD is an ancestor of `target` this is a plain fast-forward via
/// `merge --ff-only`. `git rebase` would take the sequencer path even then,
/// leaving `.git/rebase-merge/` on disk mid-op (e.g. while the LFS
/// post-checkout hook runs), and a watcher reload landing in that window shows
/// a phantom "rebase in progress".
pub fn rebase_onto(
    path: &str,
    target: &str,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    if is_fast_forward(path, target) {
        return run_git(
            path,
            &["merge", "--ff-only", "--autostash", target],
            extra_env,
        );
    }
    run_git(path, &["rebase", "--autostash", target], extra_env)
}

/// True when HEAD is an ancestor of `target` (or equal to it).
fn is_fast_forward(path: &str, target: &str) -> bool {
    let check = || -> Result<bool, git2::Error> {
        let repo = Repository::open(path)?;
        let head = repo.head()?.peel_to_commit()?.id();
        let target = repo.revparse_single(target)?.peel_to_commit()?.id();
        Ok(head == target || repo.graph_descendant_of(target, head)?)
    };
    check().unwrap_or(false)
}

/// Merge a target branch (or commit) into the current branch.
pub fn merge_branch(
    path: &str,
    target: &str,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    run_git(path, &["merge", target], extra_env)
}

/// Read the default merge message from `.git/MERGE_MSG`.
///
/// Git writes this file when a merge stops for conflicts (or for a
/// non-fast-forward merge that needs a commit message).
pub fn get_merge_message(path: &str) -> Result<String, AppError> {
    let msg_path = Path::new(path).join(".git").join("MERGE_MSG");
    std::fs::read_to_string(&msg_path)
        .map(|s| s.trim().to_string())
        .map_err(|e| AppError::Other(format!("Failed to read MERGE_MSG: {e}")))
}

/// Revert a commit (creates a new commit that undoes the given commit).
pub fn revert_commit(
    path: &str,
    commit_id: &str,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    run_git(path, &["revert", commit_id], extra_env)
}

/// Checkout a specific commit in detached HEAD state.
pub fn checkout_detached(path: &str, commit_id: &str) -> Result<String, AppError> {
    run_git(path, &["checkout", "--detach", commit_id], &[])
}

/// Create a new branch at a specific commit (without checking it out).
pub fn create_branch_at(path: &str, name: &str, commit_id: &str) -> Result<(), AppError> {
    run_git(path, &["branch", name, commit_id], &[])?;
    Ok(())
}

/// Rename a local branch.
pub fn rename_branch(path: &str, old_name: &str, new_name: &str) -> Result<String, AppError> {
    run_git(path, &["branch", "-m", old_name, new_name], &[])
}

/// Rename a branch both locally and on the remote.
///
/// 1. Rename the local branch (`git branch -m`)
/// 2. Push the new name to origin (`git push origin <new> -u`)
/// 3. Delete the old remote branch (`git push origin --delete <old>`)
/// 4. Clean up stale tracking refs
pub fn rename_branch_on_remote<F: Fn(&str)>(
    path: &str,
    old_name: &str,
    new_name: &str,
    on_progress: F,
    extra_env: &[(String, String)],
    profile_id: Option<&str>,
) -> Result<String, AppError> {
    run_git(path, &["branch", "-m", old_name, new_name], &[])?;

    let authed = forge::authenticated_remote_url(path, profile_id);

    // Push the new branch name and set upstream
    let push_result = if let Some(ref a) = authed {
        let args = a.build_args(&["push", "-u", &a.url, new_name, "--progress"]);
        let env = a.merge_env(extra_env);
        run_git_with_progress(path, &args, &on_progress, &env)
    } else {
        run_git_with_progress(
            path,
            &["push", "-u", "origin", new_name, "--progress"],
            &on_progress,
            extra_env,
        )
    };

    if let Err(e) = push_result {
        // Roll back the local rename so the user isn't left in a broken state
        let _ = run_git(path, &["branch", "-m", new_name, old_name], &[]);
        return Err(e);
    }

    // Fix tracking config after URL-based push
    if authed.is_some() {
        let _ = fixup_remote_tracking(path, new_name);
    }

    // Delete the old remote branch
    let delete_result = if let Some(ref a) = authed {
        let args = a.build_args(&["push", &a.url, "--delete", old_name]);
        let env = a.merge_env(extra_env);
        run_git(path, &args, &env)
    } else {
        run_git(path, &["push", "origin", "--delete", old_name], extra_env)
    };

    if let Err(e) = &delete_result {
        warn!("Failed to delete old remote branch {old_name}: {e}");
    }

    // Clean up stale remote tracking ref
    let _ = run_git(
        path,
        &[
            "update-ref",
            "-d",
            &format!("refs/remotes/origin/{old_name}"),
        ],
        &[],
    );

    Ok(format!(
        "Renamed '{old_name}' → '{new_name}' (local + remote)"
    ))
}

/// Delete a branch from a remote.
pub fn delete_remote_branch(
    path: &str,
    remote: &str,
    branch: &str,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    run_git(path, &["push", remote, "--delete", branch], extra_env)
}

/// Set the upstream tracking branch for the current branch.
pub fn set_upstream(path: &str, remote_branch: &str) -> Result<String, AppError> {
    run_git(path, &["branch", "--set-upstream-to", remote_branch], &[])
}

/// Stash specific files (instead of the entire working tree).
pub fn stash_push_files(
    path: &str,
    files: &[String],
    message: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    // Pre-flight: check only the selected files are accessible.
    let mut locked = Vec::new();
    for file in files {
        let full = std::path::Path::new(path).join(file);
        if !full.exists() || full.is_dir() {
            continue;
        }
        if std::fs::File::open(&full).is_err() {
            locked.push(file.clone());
        }
    }
    if !locked.is_empty() {
        return Err(AppError::Other(format!(
            "Cannot stash: {} locked or inaccessible by another process:\n{}",
            if locked.len() == 1 {
                "file is"
            } else {
                "files are"
            },
            locked.join("\n")
        )));
    }

    // `-u` so untracked paths in the selection are stashable — without it git
    // rejects the WHOLE batch with a pathspec error on the first untracked file.
    let mut args = vec!["stash", "push", "-u"];
    if let Some(msg) = message {
        args.push("-m");
        args.push(msg);
    }
    args.push("--");
    let file_refs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
    args.extend(file_refs);

    run_git(path, &args, extra_env)
}

/// Open a file or folder in the OS file manager / explorer.
pub fn show_in_folder(file_path: &str) -> Result<(), AppError> {
    let path = std::path::Path::new(file_path);
    let folder = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    open::that(folder).map_err(|e| AppError::Other(format!("Failed to open folder: {e}")))?;
    Ok(())
}

/// Open a file in the system default editor / application.
pub fn open_in_default_editor(file_path: &str) -> Result<(), AppError> {
    open::that(file_path).map_err(|e| AppError::Other(format!("Failed to open file: {e}")))?;
    Ok(())
}

/// Delete a file from the filesystem.
pub fn delete_file(file_path: &str) -> Result<(), AppError> {
    std::fs::remove_file(file_path)
        .map_err(|e| AppError::Other(format!("Failed to delete file: {e}")))?;
    Ok(())
}

/// Delete a local branch.
///
/// `force` uses `-D` (delete even if unmerged), otherwise `-d`.
pub fn delete_branch(path: &str, name: &str, force: bool) -> Result<String, AppError> {
    let flag = if force { "-D" } else { "-d" };
    run_git(path, &["branch", flag, name], &[])
}

/// Get progress info for an in-progress rebase.
///
/// Reads step/total from `.git/rebase-merge/` (or `rebase-apply/`)
/// and the current commit message from the `message` file.
pub fn get_rebase_progress(path: &str) -> Result<RebaseProgress, AppError> {
    let git_dir = Path::new(path).join(".git");
    let rebase_dir = if git_dir.join("rebase-merge").exists() {
        git_dir.join("rebase-merge")
    } else if git_dir.join("rebase-apply").exists() {
        git_dir.join("rebase-apply")
    } else {
        return Err(AppError::Other("No rebase in progress".to_string()));
    };

    let step = std::fs::read_to_string(rebase_dir.join("msgnum"))
        .unwrap_or_default()
        .trim()
        .parse::<u32>()
        .unwrap_or(0);
    let total = std::fs::read_to_string(rebase_dir.join("end"))
        .unwrap_or_default()
        .trim()
        .parse::<u32>()
        .unwrap_or(0);
    let message = std::fs::read_to_string(rebase_dir.join("message"))
        .unwrap_or_default()
        .trim()
        .to_string();

    // Try stopped-sha first (set when rebase pauses on conflict), then REBASE_HEAD
    let commit_id = std::fs::read_to_string(rebase_dir.join("stopped-sha"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .and_then(|full| {
            run_git(path, &["rev-parse", "--short", &full], &[])
                .ok()
                .map(|s| s.trim().to_string())
        })
        .or_else(|| {
            run_git(path, &["rev-parse", "--short", "REBASE_HEAD"], &[])
                .ok()
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_default();

    Ok(RebaseProgress {
        step,
        total,
        message,
        commit_id,
    })
}

/// Name of the multi-step git operation currently paused in `path`, if any.
///
/// These are the states where `.git` holds sequencer/merge metadata and HEAD is
/// mid-flight: moving HEAD, rewriting the index, or touching the worktree from
/// under them corrupts the operation, and git will happily let you do it.
/// Single source of truth for every "is an operation in progress" check.
pub fn sequencer_in_progress(path: &str) -> Option<&'static str> {
    let git_dir = Path::new(path).join(".git");

    if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
        Some("rebase")
    } else if git_dir.join("CHERRY_PICK_HEAD").exists() {
        Some("cherry-pick")
    } else if git_dir.join("REVERT_HEAD").exists() {
        Some("revert")
    } else if git_dir.join("MERGE_HEAD").exists() {
        Some("merge")
    } else {
        None
    }
}

/// Detect if a merge, rebase, cherry-pick, or revert is in progress.
pub fn get_conflict_state(path: &str) -> Result<ConflictState, AppError> {
    Ok(match sequencer_in_progress(path) {
        Some(op) => ConflictState {
            in_progress: true,
            operation: op.to_string(),
        },
        None => ConflictState {
            in_progress: false,
            operation: String::new(),
        },
    })
}

/// Abort the current in-progress operation (rebase, cherry-pick, revert, or merge).
pub fn abort_operation(path: &str) -> Result<String, AppError> {
    let state = get_conflict_state(path)?;
    match state.operation.as_str() {
        "rebase" => run_git(path, &["rebase", "--abort"], &[]),
        "cherry-pick" => run_git(path, &["cherry-pick", "--abort"], &[]),
        "revert" => run_git(path, &["revert", "--abort"], &[]),
        "merge" => run_git(path, &["merge", "--abort"], &[]),
        _ => Err(AppError::Other("No operation in progress".to_string())),
    }
}

/// Continue the current in-progress operation after conflict resolution.
///
/// When `message` is provided, writes it to the appropriate message file
/// and suppresses git's editor so the user never gets bounced out to
/// VS Code (or whatever their `core.editor` is).
pub fn continue_operation(
    path: &str,
    message: Option<String>,
    extra_env: &[(String, String)],
) -> Result<String, AppError> {
    let state = get_conflict_state(path)?;

    let mut env: Vec<(String, String)> = extra_env.to_vec();

    if let Some(ref msg) = message {
        // Write the commit message to the appropriate file so git uses it
        let git_dir = Path::new(path).join(".git");
        match state.operation.as_str() {
            "rebase" => {
                let rebase_dir = if git_dir.join("rebase-merge").exists() {
                    git_dir.join("rebase-merge")
                } else {
                    git_dir.join("rebase-apply")
                };
                std::fs::write(rebase_dir.join("message"), msg)
                    .map_err(|e| AppError::Other(format!("Failed to write rebase message: {e}")))?;
            }
            "cherry-pick" | "revert" | "merge" => {
                std::fs::write(git_dir.join("MERGE_MSG"), msg)
                    .map_err(|e| AppError::Other(format!("Failed to write merge message: {e}")))?;
            }
            _ => {}
        }
    }

    // Always suppress the editor when continuing from the UI.
    // `cat` is available on all platforms (MSYS2 on Windows, coreutils on
    // Unix). It reads the file to stdout and exits 0, leaving the commit
    // message file untouched — exactly what we need.
    env.push(("GIT_EDITOR".to_string(), "cat".to_string()));

    match state.operation.as_str() {
        "rebase" => run_git(path, &["rebase", "--continue"], &env),
        "cherry-pick" => run_git(path, &["cherry-pick", "--continue"], &env),
        "revert" => run_git(path, &["revert", "--continue"], &env),
        "merge" => run_git(path, &["merge", "--continue"], &env),
        _ => Err(AppError::Other("No operation in progress".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Only the test scaffolding builds a git Command directly; production code
    // goes through exec.rs so every invocation takes the GIT_LOCK.
    use crate::git::exec::git_cmd;

    fn init_temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("create temp dir");
        let p = dir.path().to_str().unwrap();
        git_cmd()
            .args(["init"])
            .current_dir(p)
            .output()
            .expect("git init");
        git_cmd()
            .args(["config", "user.email", "test@test.com"])
            .current_dir(p)
            .output()
            .expect("config email");
        git_cmd()
            .args(["config", "user.name", "Test"])
            .current_dir(p)
            .output()
            .expect("config name");
        // Create an initial commit so HEAD exists
        std::fs::write(dir.path().join(".gitkeep"), "").unwrap();
        git_cmd()
            .args(["add", ".gitkeep"])
            .current_dir(p)
            .output()
            .expect("add");
        git_cmd()
            .args(["commit", "-m", "init"])
            .current_dir(p)
            .output()
            .expect("commit");
        dir
    }

    #[test]
    fn root_commit_lists_files_and_diff() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        // Amending the root commit keeps it parentless.
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        run_git(p, &["add", "a.txt"], &[]).unwrap();
        run_git(p, &["commit", "--amend", "-m", "init"], &[]).unwrap();
        let head = run_git(p, &["rev-parse", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();

        let files = get_commit_files(p, &head).unwrap();
        assert!(files.iter().any(|f| f.path == "a.txt"));
        assert!(files.iter().any(|f| f.path == ".gitkeep"));

        let diff = get_commit_file_diff(p, &head, "a.txt").unwrap();
        assert!(!diff.hunks.is_empty());
    }

    #[test]
    fn stages_path_longer_than_windows_max_path() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let rel = format!("{}/{}/file.longextension", "a".repeat(120), "b".repeat(120));
        let abs = dir.path().join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, "hi\n").unwrap();

        stage_files(p, std::slice::from_ref(&rel)).unwrap();

        let status = get_status(p).unwrap();
        assert!(status.iter().any(|f| f.path == rel && f.is_staged));
    }

    #[test]
    fn untracked_large_binary_is_binary_not_truncated() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        png.resize(2_000_000, b'x');
        std::fs::write(dir.path().join("big.png"), &png).unwrap();

        let diff = get_file_diff(p, "big.png", false).unwrap();
        assert!(diff.is_binary);
        assert!(!diff.is_truncated);
    }

    #[test]
    fn conflict_contents_flags_binary_image_and_skips_text() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        // PNG-like blobs with NUL bytes → git's binary heuristic trips.
        let ours_png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x00, 0x01, 0x02, 0x03];
        let theirs_png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x00, 0xAA, 0xBB, 0xCC];

        let main = run_git(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();

        // Branch A adds img.png
        run_git(p, &["checkout", "-b", "branch-a"], &[]).unwrap();
        std::fs::write(dir.path().join("img.png"), ours_png).unwrap();
        run_git(p, &["add", "img.png"], &[]).unwrap();
        run_git(p, &["commit", "-m", "a adds img"], &[]).unwrap();

        // Branch B adds a conflicting img.png
        run_git(p, &["checkout", &main], &[]).unwrap();
        run_git(p, &["checkout", "-b", "branch-b"], &[]).unwrap();
        std::fs::write(dir.path().join("img.png"), theirs_png).unwrap();
        run_git(p, &["add", "img.png"], &[]).unwrap();
        run_git(p, &["commit", "-m", "b adds img"], &[]).unwrap();

        // Merge A into B → add/add conflict on the binary file.
        run_git(p, &["checkout", "branch-a"], &[]).unwrap();
        let _ = run_git(p, &["merge", "branch-b"], &[]); // expected to fail (conflict)

        let contents = get_conflict_contents(p, "img.png").unwrap();
        assert!(contents.is_binary, "binary file should be flagged");
        assert!(
            contents.ours.is_empty(),
            "binary text content must be empty"
        );
        assert!(
            contents.theirs.is_empty(),
            "binary text content must be empty"
        );
        assert!(contents.base.is_none());
        assert!(contents.ours_image.is_some(), "image preview should be set");
        assert!(
            contents.theirs_image.is_some(),
            "image preview should be set"
        );
        // The two sides differ, so their previews must differ too.
        assert_ne!(contents.ours_image, contents.theirs_image);
    }

    #[test]
    fn conflict_contents_keeps_text_for_text_files() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let main = run_git(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();

        run_git(p, &["checkout", "-b", "branch-a"], &[]).unwrap();
        std::fs::write(dir.path().join("note.txt"), "alpha\n").unwrap();
        run_git(p, &["add", "note.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "a"], &[]).unwrap();

        run_git(p, &["checkout", &main], &[]).unwrap();
        run_git(p, &["checkout", "-b", "branch-b"], &[]).unwrap();
        std::fs::write(dir.path().join("note.txt"), "beta\n").unwrap();
        run_git(p, &["add", "note.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "b"], &[]).unwrap();

        run_git(p, &["checkout", "branch-a"], &[]).unwrap();
        let _ = run_git(p, &["merge", "branch-b"], &[]);

        let contents = get_conflict_contents(p, "note.txt").unwrap();
        assert!(!contents.is_binary);
        assert_eq!(contents.ours.trim(), "alpha");
        assert_eq!(contents.theirs.trim(), "beta");
        assert!(contents.ours_image.is_none());
        assert!(contents.theirs_image.is_none());
    }

    /// Commit a file with a known message, returning the new commit's SHA.
    fn commit_file(dir: &tempfile::TempDir, name: &str, body: &str, message: &str) -> String {
        let p = dir.path().to_str().unwrap();
        std::fs::write(dir.path().join(name), body).unwrap();
        run_git(p, &["add", name], &[]).unwrap();
        run_git(p, &["commit", "-m", message], &[]).unwrap();
        capture(p, &["rev-parse", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn push_after_amend_is_rejected_as_non_fast_forward_and_force_push_lands() {
        let remote = tempfile::tempdir().unwrap();
        let rp = remote.path().to_str().unwrap();
        run_git(rp, &["init", "--bare"], &[]).unwrap();
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        run_git(p, &["remote", "add", "origin", rp], &[]).unwrap();

        // No upstream yet: the -u fallback still sets it up.
        commit_file(&dir, "a.txt", "a\n", "first");
        push(p, |_| {}, &[], None).unwrap();

        run_git(p, &["commit", "--amend", "-m", "amended"], &[]).unwrap();
        // The frontend keys the force-push dialog on this text.
        let err = push(p, |_| {}, &[], None).unwrap_err().to_string();
        assert!(err.contains("non-fast-forward"), "{err}");

        force_push(p, |_| {}, &[], None).unwrap();
        let head = capture(p, &["rev-parse", "HEAD"], &[]).unwrap();
        let remote_head = capture(rp, &["rev-parse", "HEAD"], &[]).unwrap();
        assert_eq!(head, remote_head);
    }

    fn log_subjects(p: &str) -> Vec<String> {
        capture(p, &["log", "--format=%s"], &[])
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn reword_rewrites_a_historical_commit_and_replays_the_rest() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let middle = commit_file(&dir, "a.txt", "a\n", "middle commit");
        commit_file(&dir, "b.txt", "b\n", "tip commit");

        let tip_tree_before = capture(p, &["rev-parse", "HEAD^{tree}"], &[]).unwrap();
        let tip_committer_before = capture(p, &["log", "-1", "--format=%cI"], &[]).unwrap();
        let middle_author_before =
            capture(p, &["log", "-1", "--format=%an %ae %aI", &middle], &[]).unwrap();

        reword_commit(p, &middle, "reworded middle", &[]).unwrap();

        assert_eq!(
            log_subjects(p),
            vec!["tip commit", "reworded middle", "init"]
        );
        // Content is untouched: the tip still points at the same tree.
        assert_eq!(
            capture(p, &["rev-parse", "HEAD^{tree}"], &[]).unwrap(),
            tip_tree_before
        );
        // Replayed descendants keep their original committer date, so rewording
        // one commit doesn't restamp the graph with today's date.
        assert_eq!(
            capture(p, &["log", "-1", "--format=%cI"], &[]).unwrap(),
            tip_committer_before
        );
        // The reworded commit keeps its original author.
        assert_eq!(
            capture(p, &["log", "-1", "--format=%an %ae %aI", "HEAD~1"], &[]).unwrap(),
            middle_author_before
        );
    }

    #[test]
    fn reword_leaves_the_working_tree_and_index_alone() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let first = commit_file(&dir, "a.txt", "a\n", "first");
        commit_file(&dir, "b.txt", "b\n", "second");

        // One staged change and one unstaged change in flight.
        std::fs::write(dir.path().join("a.txt"), "staged\n").unwrap();
        run_git(p, &["add", "a.txt"], &[]).unwrap();
        std::fs::write(dir.path().join("b.txt"), "unstaged\n").unwrap();

        reword_commit(p, &first, "first, reworded", &[]).unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "staged\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "unstaged\n"
        );
        let staged = capture(p, &["diff", "--cached", "--name-only"], &[]).unwrap();
        assert_eq!(staged.trim(), "a.txt", "staged change must stay staged");
    }

    #[test]
    fn reword_of_head_and_of_the_root_commit_both_work() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let root = capture(p, &["rev-parse", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();

        // Root commit: no parents to rewrite.
        reword_commit(p, &root, "root, reworded", &[]).unwrap();
        assert_eq!(log_subjects(p), vec!["root, reworded"]);

        // HEAD is just the degenerate case of an empty replay range.
        commit_file(&dir, "a.txt", "a\n", "second");
        reword_commit(p, "HEAD", "second, reworded", &[]).unwrap();
        assert_eq!(log_subjects(p), vec!["second, reworded", "root, reworded"]);
    }

    #[test]
    fn reword_can_be_undone() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let first = commit_file(&dir, "a.txt", "a\n", "first");
        let tip_before = commit_file(&dir, "b.txt", "b\n", "second");

        reword_commit(p, &first, "first, reworded", &[]).unwrap();
        assert!(get_undo_action(p).unwrap().can_undo);

        undo_last(p, &[]).unwrap();
        assert_eq!(
            capture(p, &["rev-parse", "HEAD"], &[]).unwrap().trim(),
            tip_before
        );
    }

    #[test]
    fn reword_refuses_merges_in_range_and_commits_off_the_branch() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let main = capture(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();
        let base = commit_file(&dir, "a.txt", "a\n", "base");

        // A commit that lives only on a side branch.
        run_git(p, &["checkout", "-b", "side"], &[]).unwrap();
        let side = commit_file(&dir, "side.txt", "s\n", "side work");

        run_git(p, &["checkout", &main], &[]).unwrap();
        commit_file(&dir, "main.txt", "m\n", "main work");

        assert!(
            reword_commit(p, &side, "nope", &[]).is_err(),
            "a commit off the current branch must be refused"
        );

        run_git(p, &["merge", "--no-ff", "-m", "merge side", "side"], &[]).unwrap();
        assert!(
            reword_commit(p, &base, "nope", &[]).is_err(),
            "a merge commit in the replay range must be refused"
        );
        // The merge commit itself is still the tip, so rewording it is fine.
        assert!(reword_commit(p, "HEAD", "merge side, reworded", &[]).is_ok());
        assert_eq!(
            capture(p, &["rev-list", "--count", "--merges", "HEAD"], &[])
                .unwrap()
                .trim(),
            "1",
            "rewording a merge must preserve both parents"
        );
    }

    #[test]
    fn reword_preserves_messages_containing_separator_characters() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        // Record/unit separators in a message must survive the replay verbatim:
        // a delimiter collision here would silently truncate history.
        let gnarly = "tip \u{1e} subject \u{1f} too\n\nbody line\n";
        let first = commit_file(&dir, "a.txt", "a\n", "first");
        std::fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        run_git(p, &["add", "b.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", gnarly], &[]).unwrap();

        reword_commit(p, &first, "first, reworded", &[]).unwrap();

        assert_eq!(
            capture(p, &["log", "-1", "--format=%B"], &[])
                .unwrap()
                .trim(),
            gnarly.trim(),
            "replayed message must survive verbatim"
        );
    }

    #[test]
    fn reword_returns_the_reworded_commits_sha_not_the_new_tip() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let first = commit_file(&dir, "a.txt", "a\n", "first");
        commit_file(&dir, "b.txt", "b\n", "second");

        let returned = reword_commit(p, &first, "first, reworded", &[]).unwrap();

        // Callers use this to follow a selection, so it has to name the commit
        // that was reworded — not the branch tip the replay ended on.
        assert_eq!(
            capture(p, &["log", "-1", "--format=%s", &returned], &[])
                .unwrap()
                .trim(),
            "first, reworded"
        );
        assert_ne!(
            returned,
            capture(p, &["rev-parse", "HEAD"], &[]).unwrap().trim()
        );
    }

    #[test]
    fn reword_survives_log_show_signature_being_on() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        // This config prepends signature lines to `git log` output, which would
        // otherwise land in the first metadata field and poison every SHA.
        run_git(p, &["config", "log.showSignature", "true"], &[]).unwrap();

        let first = commit_file(&dir, "a.txt", "a\n", "first");
        commit_file(&dir, "b.txt", "b\n", "second");
        commit_file(&dir, "c.txt", "c\n", "third");

        reword_commit(p, &first, "first, reworded", &[]).unwrap();
        assert_eq!(
            log_subjects(p),
            vec!["third", "second", "first, reworded", "init"]
        );
    }

    #[test]
    fn reword_refuses_non_utf8_history_instead_of_mangling_it() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let first = commit_file(&dir, "a.txt", "a\n", "first");

        // A Latin-1 message with no encoding header: lossy decoding would swap
        // the 0xE9 byte for U+FFFD and bake that into the replayed commit. Both
        // `git commit` and `commit-tree` transcode the message to UTF-8, so the
        // object has to be written raw to reproduce real legacy history.
        use std::io::Write;
        let tree = capture(p, &["rev-parse", "HEAD^{tree}"], &[])
            .unwrap()
            .trim()
            .to_string();
        let mut object = format!(
            "tree {tree}\nparent {first}\n\
             author T <t@t.com> 1700000000 +0000\n\
             committer T <t@t.com> 1700000000 +0000\n\n"
        )
        .into_bytes();
        object.extend_from_slice(&[b'c', b'a', b'f', 0xE9, b'\n']);

        let mut child = git_cmd()
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .current_dir(p)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&object).unwrap();
        let raw = child.wait_with_output().unwrap();
        let tip_before = String::from_utf8_lossy(&raw.stdout).trim().to_string();
        run_git(p, &["update-ref", "HEAD", &tip_before], &[]).unwrap();

        assert!(reword_commit(p, &first, "first, reworded", &[]).is_err());
        assert_eq!(
            capture(p, &["rev-parse", "HEAD"], &[]).unwrap().trim(),
            tip_before,
            "the branch must be left alone"
        );
    }

    #[test]
    fn reword_aborts_rather_than_dropping_signatures_when_signing_fails() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let first = commit_file(&dir, "a.txt", "a\n", "first");
        commit_file(&dir, "b.txt", "b\n", "second");
        let tip_before = capture(p, &["rev-parse", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();

        // Signing is on but can't work. Silently writing unsigned commits would
        // strip verification off the whole replayed tail, so this must fail.
        run_git(p, &["config", "commit.gpgsign", "true"], &[]).unwrap();
        run_git(
            p,
            &["config", "gpg.program", "definitely-not-a-real-gpg"],
            &[],
        )
        .unwrap();

        assert!(reword_commit(p, &first, "first, reworded", &[]).is_err());
        assert_eq!(
            capture(p, &["rev-parse", "HEAD"], &[]).unwrap().trim(),
            tip_before,
            "a failed reword must leave the branch where it was"
        );
    }

    #[test]
    fn reword_impact_counts_commits_and_flags_refs_left_behind() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let main = capture(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();
        let shared = commit_file(&dir, "a.txt", "a\n", "shared");
        run_git(p, &["tag", "v1"], &[]).unwrap();
        run_git(p, &["branch", "other"], &[]).unwrap();
        commit_file(&dir, "b.txt", "b\n", "tip");

        let impact = reword_impact(p, &shared).unwrap();
        assert!(impact.blocker.is_none());
        assert_eq!(impact.commit_count, 2, "the target plus one descendant");
        assert!(impact.pushed_to.is_empty(), "nothing has been pushed");
        // Both the sibling branch and the tag contain the commit and would be
        // left pointing at the old chain — the current branch must not be listed.
        assert!(impact.stranded_refs.contains(&"other".to_string()));
        assert!(impact.stranded_refs.contains(&"v1".to_string()));
        assert!(!impact.stranded_refs.contains(&main));
    }

    #[test]
    fn reword_impact_reports_the_same_blockers_as_the_rewrite() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let main = capture(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();
        run_git(p, &["checkout", "-q", "-b", "side"], &[]).unwrap();
        let side = commit_file(&dir, "s.txt", "s\n", "side work");
        run_git(p, &["checkout", "-q", &main], &[]).unwrap();

        let impact = reword_impact(p, &side).unwrap();
        assert!(
            impact.blocker.is_some(),
            "off-branch commit must be blocked"
        );
        assert_eq!(impact.commit_count, 0);
        assert!(reword_commit(p, &side, "nope", &[]).is_err());
    }

    #[test]
    fn status_shows_untracked_file() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        std::fs::write(dir.path().join("new.txt"), "hello").unwrap();

        let status = get_status(p).unwrap();
        let untracked: Vec<_> = status
            .iter()
            .filter(|f| f.status_type == "untracked")
            .collect();
        assert_eq!(untracked.len(), 1);
        assert_eq!(untracked[0].path, "new.txt");
        assert!(!untracked[0].is_staged);
    }

    #[test]
    fn status_shows_staged_and_modified() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        // Create and stage a file
        std::fs::write(dir.path().join("a.txt"), "v1").unwrap();
        git_cmd()
            .args(["add", "a.txt"])
            .current_dir(p)
            .output()
            .unwrap();

        let status = get_status(p).unwrap();
        let staged: Vec<_> = status
            .iter()
            .filter(|f| f.is_staged && f.path == "a.txt")
            .collect();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].status_type, "added");

        // Modify after staging → should appear as both staged (added) and unstaged (modified)
        std::fs::write(dir.path().join("a.txt"), "v2").unwrap();
        let status = get_status(p).unwrap();
        let entries: Vec<_> = status.iter().filter(|f| f.path == "a.txt").collect();
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .any(|f| f.is_staged && f.status_type == "added"));
        assert!(entries
            .iter()
            .any(|f| !f.is_staged && f.status_type == "modified"));
    }

    #[test]
    fn staged_rename_reports_both_paths_and_unstages_cleanly() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        std::fs::write(dir.path().join("orig.txt"), "same content\nlines\n").unwrap();
        run_git(p, &["add", "orig.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "add orig"], &[]).unwrap();
        run_git(p, &["mv", "orig.txt", "renamed.txt"], &[]).unwrap();

        let status = get_status(p).unwrap();
        let renamed = status
            .iter()
            .find(|f| f.status_type == "renamed")
            .expect("staged rename row");
        assert_eq!(renamed.path, "renamed.txt");
        assert_eq!(renamed.old_path.as_deref(), Some("orig.txt"));
        assert!(renamed.is_staged);

        // Unstaging resets both index entries — the rename halves.
        unstage_files(p, &["renamed.txt".into(), "orig.txt".into()]).unwrap();
        let status = get_status(p).unwrap();
        assert!(status.iter().all(|f| !f.is_staged));
        assert!(status.iter().any(|f| f.path == "renamed.txt"));
    }

    #[test]
    fn status_shows_deleted_file() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        std::fs::write(dir.path().join("del.txt"), "bye").unwrap();
        git_cmd()
            .args(["add", "del.txt"])
            .current_dir(p)
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "add del.txt"])
            .current_dir(p)
            .output()
            .unwrap();

        std::fs::remove_file(dir.path().join("del.txt")).unwrap();

        let status = get_status(p).unwrap();
        let deleted: Vec<_> = status
            .iter()
            .filter(|f| f.path == "del.txt" && f.status_type == "deleted")
            .collect();
        assert_eq!(deleted.len(), 1);
        assert!(!deleted[0].is_staged);
    }

    #[test]
    fn status_shows_nested_untracked_files() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        std::fs::write(dir.path().join("sub/a.txt"), "a").unwrap();
        std::fs::write(dir.path().join("sub/deep/b.txt"), "b").unwrap();

        let status = get_status(p).unwrap();
        let untracked: Vec<_> = status
            .iter()
            .filter(|f| f.status_type == "untracked")
            .collect();
        // -uall expands directories, so we get individual files
        assert_eq!(untracked.len(), 2);
        assert!(untracked.iter().any(|f| f.path == "sub/a.txt"));
        assert!(untracked.iter().any(|f| f.path == "sub/deep/b.txt"));
    }

    #[test]
    fn status_empty_repo_returns_empty() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let status = get_status(p).unwrap();
        assert!(status.is_empty());
    }

    #[test]
    fn discard_files_handles_mixed_tracked_and_untracked() {
        // Regression: a single `git checkout -- <a> <b>` aborts the whole batch
        // with a pathspec error when any path is untracked, leaving tracked
        // modifications un-reverted. discard_files must revert the tracked file
        // AND remove the untracked one even when both are passed together.
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        // Commit a tracked file
        std::fs::write(dir.path().join("tracked.txt"), "v1").unwrap();
        git_cmd()
            .args(["add", "tracked.txt"])
            .current_dir(p)
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "add tracked"])
            .current_dir(p)
            .output()
            .unwrap();

        // Modify the tracked file and add an untracked one
        std::fs::write(dir.path().join("tracked.txt"), "modified").unwrap();
        std::fs::write(dir.path().join("untracked.txt"), "new").unwrap();

        discard_files(
            p,
            &["tracked.txt".to_string(), "untracked.txt".to_string()],
            true,
        )
        .unwrap();

        // Tracked file reverted to its committed content
        let contents = std::fs::read_to_string(dir.path().join("tracked.txt")).unwrap();
        assert_eq!(contents, "v1");
        // Untracked file removed
        assert!(!dir.path().join("untracked.txt").exists());
        // Working tree is clean
        assert!(get_status(p).unwrap().is_empty());
    }

    #[test]
    fn discard_unstaged_keeps_staged_changes() {
        // Regression: discarding from the Unstaged list ran `git reset HEAD`
        // first, wiping the staged half of a partially staged file too.
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let file = dir.path().join("f.txt");

        std::fs::write(&file, "v1").unwrap();
        git_cmd()
            .args(["add", "f.txt"])
            .current_dir(p)
            .output()
            .unwrap();
        git_cmd()
            .args(["commit", "-m", "v1"])
            .current_dir(p)
            .output()
            .unwrap();
        std::fs::write(&file, "staged").unwrap();
        git_cmd()
            .args(["add", "f.txt"])
            .current_dir(p)
            .output()
            .unwrap();
        std::fs::write(&file, "unstaged").unwrap();

        discard_files(p, &["f.txt".to_string()], false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "staged");
        let staged = git_cmd()
            .args(["diff", "--cached", "--name-only"])
            .current_dir(p)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&staged.stdout).trim(), "f.txt");

        discard_files(p, &["f.txt".to_string()], true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1");
        assert!(get_status(p).unwrap().is_empty());
    }

    /// Covers the stdin-fed mutation path (`run_git_stdin`) end to end: a patch
    /// that never reaches git's stdin fails silently as "nothing staged".
    #[test]
    fn stage_patch_stages_only_the_patched_hunk() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        std::fs::write(
            dir.path().join("a.txt"),
            "one
two
",
        )
        .unwrap();
        run_git(p, &["add", "a.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "add a"], &[]).unwrap();

        std::fs::write(
            dir.path().join("a.txt"),
            "one
two
three
",
        )
        .unwrap();
        let patch = "diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -2,0 +3 @@
+three
";
        stage_patch(p, patch).unwrap();

        assert_eq!(
            capture(p, &["diff", "--cached", "--name-only"], &[])
                .unwrap()
                .trim(),
            "a.txt"
        );

        unstage_patch(p, patch).unwrap();
        assert!(capture(p, &["diff", "--cached", "--name-only"], &[])
            .unwrap()
            .trim()
            .is_empty());
    }

    #[test]
    fn stash_push_saves_tracked_and_untracked_and_pop_restores() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        // init_temp_repo only commits .gitkeep — commit tracked.txt first, or
        // this test silently covers the untracked path twice.
        std::fs::write(dir.path().join("tracked.txt"), "v1").unwrap();
        run_git(p, &["add", "tracked.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "add tracked"], &[]).unwrap();

        std::fs::write(dir.path().join("tracked.txt"), "change").unwrap();
        std::fs::write(dir.path().join("untracked.txt"), "new").unwrap();

        stash_push(p, Some("wip"), &[]).unwrap();
        // Tracked file went back to its committed content, untracked one is gone.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tracked.txt")).unwrap(),
            "v1"
        );
        assert!(!dir.path().join("untracked.txt").exists());
        assert_eq!(list_stashes(p).unwrap().len(), 1);
        assert!(get_status(p).unwrap().is_empty());

        stash_pop(p, 0).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tracked.txt")).unwrap(),
            "change"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("untracked.txt")).unwrap(),
            "new"
        );
    }

    /// A conflicting pop reports on stdout only — the error must still say what
    /// happened, and the stash must survive.
    #[test]
    fn conflicting_stash_pop_reports_conflict_and_keeps_stash() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let f = dir.path().join("f.txt");

        std::fs::write(&f, "a").unwrap();
        run_git(p, &["add", "f.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "a"], &[]).unwrap();
        std::fs::write(&f, "b").unwrap();
        stash_push(p, None, &[]).unwrap();
        std::fs::write(&f, "c").unwrap();
        run_git(p, &["commit", "-am", "c"], &[]).unwrap();

        let err = stash_pop(p, 0).unwrap_err().to_string();
        assert!(err.contains("Stash applied with conflicts"), "{err}");
        assert_eq!(list_stashes(p).unwrap().len(), 1);
    }

    /// Auto-stash switch (stash with marker, then checkout) undoes as one step:
    /// back to the origin branch with the WIP popped. A later plain switch to
    /// the same target must not be mistaken for it.
    #[test]
    fn autostash_switch_undoes_checkout_and_stash_together() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let main = run_git(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();
        run_git(p, &["branch", "b"], &[]).unwrap();
        std::fs::write(dir.path().join(".gitkeep"), "wip").unwrap();
        std::fs::write(dir.path().join("new.txt"), "new").unwrap();

        stash_push(p, Some("prefetch-autostash → b"), &[]).unwrap();
        checkout_branch(p, "b").unwrap();

        let undo = get_undo_action(p).unwrap();
        assert!(undo.can_undo);
        assert!(
            undo.description.contains("restore stashed"),
            "{}",
            undo.description
        );

        // New WIP on the target would mix with the popped stash: refused, but
        // the combined undo comes back once the tree is clean again.
        std::fs::write(dir.path().join("later.txt"), "x").unwrap();
        assert!(!get_undo_action(p).unwrap().can_undo);
        assert!(undo_last(p, &[]).is_err());
        std::fs::remove_file(dir.path().join("later.txt")).unwrap();

        undo_last(p, &[]).unwrap();
        let head = run_git(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[]).unwrap();
        assert_eq!(head.trim(), main);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".gitkeep")).unwrap(),
            "wip"
        );
        assert!(dir.path().join("new.txt").exists());
        assert!(list_stashes(p).unwrap().is_empty());

        // Stash again, but reach `b` via a detour: the chain is broken.
        stash_push(p, Some("prefetch-autostash → b"), &[]).unwrap();
        // The stash's own `reset: moving to HEAD` moved nothing: not undoable.
        assert!(!get_undo_action(p).unwrap().can_undo);
        checkout_branch(p, "b").unwrap();
        checkout_branch(p, &main).unwrap();
        checkout_branch(p, "b").unwrap();
        let undo = get_undo_action(p).unwrap();
        assert!(
            !undo.description.contains("restore stashed"),
            "{}",
            undo.description
        );

        // Discard All on the stash's commit must not stand in for the stash.
        checkout_branch(p, &main).unwrap();
        std::fs::write(dir.path().join(".gitkeep"), "edit").unwrap();
        discard_all(p).unwrap();
        checkout_branch(p, "b").unwrap();
        let undo = get_undo_action(p).unwrap();
        assert!(
            !undo.description.contains("restore stashed"),
            "{}",
            undo.description
        );
    }

    /// Rebasing onto a branch that's purely ahead is a real fast-forward: no
    /// sequencer state, dirty WIP carried over, reflog reads as a merge.
    #[test]
    fn rebase_onto_descendant_fast_forwards() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();
        let main = run_git(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();
        run_git(p, &["checkout", "-b", "feature"], &[]).unwrap();
        let tip = commit_file(&dir, "f.txt", "f\n", "feat");
        run_git(p, &["checkout", &main], &[]).unwrap();
        std::fs::write(dir.path().join(".gitkeep"), "wip").unwrap();

        rebase_onto(p, "feature", &[]).unwrap();

        let head = capture(p, &["rev-parse", "HEAD"], &[]).unwrap();
        assert_eq!(head.trim(), tip);
        assert_eq!(sequencer_in_progress(p), None);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".gitkeep")).unwrap(),
            "wip"
        );
        let reflog = capture(p, &["reflog", "-1", "--format=%gs"], &[]).unwrap();
        assert!(reflog.starts_with("merge"), "{reflog}");
    }

    /// A paused rebase must be inert to undo: the top reflog entry is the
    /// rebase's own start marker, and resetting onto it strands the sequencer —
    /// the following `--continue` then reports success on an unrebased branch.
    #[test]
    fn undo_is_refused_while_a_rebase_is_in_progress() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        let main = run_git(p, &["rev-parse", "--abbrev-ref", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();

        run_git(p, &["checkout", "-b", "feature"], &[]).unwrap();
        std::fs::write(
            dir.path().join("f.txt"),
            "feature
",
        )
        .unwrap();
        run_git(p, &["add", "f.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "feat"], &[]).unwrap();

        run_git(p, &["checkout", &main], &[]).unwrap();
        std::fs::write(
            dir.path().join("f.txt"),
            "main
",
        )
        .unwrap();
        run_git(p, &["add", "f.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "main change"], &[]).unwrap();

        run_git(p, &["checkout", "feature"], &[]).unwrap();
        let _ = run_git(p, &["rebase", &main], &[]); // expected to fail (conflict)

        assert_eq!(sequencer_in_progress(p), Some("rebase"));
        assert_eq!(get_conflict_state(p).unwrap().operation, "rebase");

        let action = get_undo_action(p).unwrap();
        assert!(
            !action.can_undo,
            "undo must be unavailable mid-rebase, got: {}",
            action.description
        );
        assert!(
            undo_last(p, &[]).is_err(),
            "undo_last must refuse mid-rebase"
        );

        // The rebase is still intact and can be aborted normally.
        abort_operation(p).unwrap();
        assert_eq!(sequencer_in_progress(p), None);
        assert!(get_undo_action(p).unwrap().can_undo);
    }

    /// A conflicted `git revert` sets REVERT_HEAD (alongside MERGE_HEAD) and must
    /// be reported as a revert, not a merge — abort/continue dispatch on it.
    #[test]
    fn revert_conflict_is_detected_as_revert_not_merge() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        std::fs::write(
            dir.path().join("f.txt"),
            "one
",
        )
        .unwrap();
        run_git(p, &["add", "f.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "add one"], &[]).unwrap();

        let target = run_git(p, &["rev-parse", "HEAD"], &[])
            .unwrap()
            .trim()
            .to_string();

        std::fs::write(
            dir.path().join("f.txt"),
            "two
",
        )
        .unwrap();
        run_git(p, &["add", "f.txt"], &[]).unwrap();
        run_git(p, &["commit", "-m", "change to two"], &[]).unwrap();

        // Reverting the older commit conflicts with the newer edit to the same line.
        let _ = run_git(p, &["revert", "--no-edit", &target], &[]);

        assert_eq!(sequencer_in_progress(p), Some("revert"));
        assert_eq!(get_conflict_state(p).unwrap().operation, "revert");
        assert!(!get_undo_action(p).unwrap().can_undo);
        // No MERGE_HEAD, but it's not a stash apply either.
        assert_ne!(
            get_conflict_contents(p, "f.txt").unwrap().theirs_branch,
            "stash"
        );

        abort_operation(p).unwrap();
        assert_eq!(sequencer_in_progress(p), None);
    }

    #[test]
    fn untracked_files_get_the_same_line_counts_as_once_staged() {
        let dir = init_temp_repo();
        let p = dir.path().to_str().unwrap();

        std::fs::write(dir.path().join("new.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(dir.path().join("no_eol.txt"), "a\nb").unwrap();
        std::fs::write(dir.path().join("bin.dat"), [0x00u8, 0x01, 0x02]).unwrap();

        fn pick(files: &[FileStatus], name: &str, staged: bool) -> (Option<u32>, Option<u32>) {
            let f = files
                .iter()
                .find(|f| f.path == name && f.is_staged == staged)
                .unwrap_or_else(|| panic!("{name} missing (staged={staged})"));
            (f.additions, f.deletions)
        }

        let untracked = get_status(p).unwrap();
        assert_eq!(pick(&untracked, "new.txt", false), (Some(3), Some(0)));
        assert_eq!(pick(&untracked, "no_eol.txt", false), (Some(2), Some(0)));
        // binary → no counts, same as numstat's `-\t-`
        assert_eq!(pick(&untracked, "bin.dat", false), (None, None));

        // Staging must not change the numbers — that consistency is the point.
        git_cmd()
            .args(["add", "-A"])
            .current_dir(p)
            .output()
            .expect("add");
        let staged = get_status(p).unwrap();
        assert_eq!(pick(&staged, "new.txt", true), (Some(3), Some(0)));
        assert_eq!(pick(&staged, "no_eol.txt", true), (Some(2), Some(0)));
        assert_eq!(pick(&staged, "bin.dat", true), (None, None));
    }
}
