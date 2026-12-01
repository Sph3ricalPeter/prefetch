import { invoke } from "@tauri-apps/api/core";
import type {
  BranchInfo,
  Brief,
  IntentMark,
  CiJob,
  CommitSuggestion,
  ConflictContents,
  ConflictState,
  FileDiff,
  FileStatus,
  ForgeRepo,
  ForgeStatus,
  GitIdentity,
  GraphData,
  LfsInfo,
  Pipeline,
  PrInfo,
  RebaseProgress,
  RewordImpact,
  StashInfo,
  Story,
  TagInfo,
  UndoAction,
  UnityObjectChange,
  WipBriefs,
  WorktreeInfo,
} from "@/types/git";
import type { ActiveProfileConfig } from "@/types/profile";
import { traceIpc } from "@/lib/tracing";

/** Traced invoke — wraps every IPC call with performance marks. */
async function tracedInvoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  const end = traceIpc(command);
  try {
    return await invoke<T>(command, args);
  } finally {
    try { end(); } catch { /* perf cleanup is best-effort */ }
  }
}

export async function openRepo(path: string): Promise<string> {
  return tracedInvoke<string>("open_repo", { path });
}

export async function cloneRepo(url: string, targetPath: string, profileId?: string): Promise<string> {
  return tracedInvoke<string>("clone_repo", { url, targetPath, profileId: profileId ?? null });
}

export async function getCommits(limit?: number): Promise<GraphData> {
  return tracedInvoke<GraphData>("get_commits", { limit });
}

export async function getBranches(): Promise<BranchInfo[]> {
  return tracedInvoke<BranchInfo[]>("get_branches");
}

/** Branches + tags sorted by their tip commit's committerdate, MRU first. */
export async function getRefMru(): Promise<Array<[string, number]>> {
  return tracedInvoke<Array<[string, number]>>("get_ref_mru");
}

export async function checkoutBranch(name: string): Promise<void> {
  return tracedInvoke<void>("checkout_branch", { name });
}

export async function resetBranchToRemote(
  branch: string,
  remoteRef: string,
): Promise<void> {
  return tracedInvoke<void>("reset_branch_to_remote", { branch, remoteRef });
}

export async function createBranchCmd(name: string): Promise<void> {
  return tracedInvoke<void>("create_branch", { name });
}

export async function fetchRepo(): Promise<string> {
  return tracedInvoke<string>("fetch_repo");
}

export async function pullRepo(): Promise<string> {
  return tracedInvoke<string>("pull_repo");
}

export async function pushRepo(): Promise<string> {
  return tracedInvoke<string>("push_repo");
}

export async function forcePushRepo(): Promise<string> {
  return tracedInvoke<string>("force_push_repo");
}

// ── Worktrees ────────────────────────────────────────────────────────────────

export async function getWorktrees(): Promise<WorktreeInfo[]> {
  return tracedInvoke<WorktreeInfo[]>("list_worktrees");
}

/** Sibling-of-the-repo path suggested for a new worktree tracking `branch`. */
export async function suggestWorktreePath(branch: string): Promise<string> {
  return tracedInvoke<string>("suggest_worktree_path", { branch });
}

export async function addWorktreeCmd(worktreePath: string, branch: string): Promise<void> {
  return tracedInvoke<void>("add_worktree", { worktreePath, branch });
}

export async function removeWorktreeCmd(worktreePath: string, force: boolean): Promise<void> {
  return tracedInvoke<void>("remove_worktree", { worktreePath, force });
}

export async function pruneWorktreesCmd(): Promise<string> {
  return tracedInvoke<string>("prune_worktrees");
}

export async function showWorktreeInFolder(worktreePath: string): Promise<void> {
  return tracedInvoke<void>("show_worktree_in_folder", { worktreePath });
}

export async function getFileStatus(): Promise<FileStatus[]> {
  return tracedInvoke<FileStatus[]>("get_file_status");
}

export async function getFileDiff(
  filePath: string,
  staged: boolean,
): Promise<FileDiff> {
  return tracedInvoke<FileDiff>("get_file_diff", { filePath, staged });
}

/** `includeStaged` false reverts only the working tree (to the index), keeping staged changes. */
export async function discardFiles(paths: string[], includeStaged: boolean): Promise<void> {
  return tracedInvoke<void>("discard_files", { paths, includeStaged });
}

export async function discardAllChanges(): Promise<void> {
  return tracedInvoke<void>("discard_all_changes");
}

export async function stageFiles(paths: string[]): Promise<void> {
  return tracedInvoke<void>("stage_files", { paths });
}

export async function unstageFiles(paths: string[]): Promise<void> {
  return tracedInvoke<void>("unstage_files", { paths });
}

export async function stagePatch(patch: string): Promise<void> {
  return tracedInvoke<void>("stage_patch", { patch });
}

export async function unstagePatch(patch: string): Promise<void> {
  return tracedInvoke<void>("unstage_patch", { patch });
}

export async function getConflictContents(filePath: string): Promise<ConflictContents> {
  return tracedInvoke<ConflictContents>("get_conflict_contents", { filePath });
}

export async function resolveConflictManual(filePath: string, content: string): Promise<void> {
  return tracedInvoke<void>("resolve_conflict_manual", { filePath, content });
}

export async function createCommit(
  message: string,
  amend: boolean,
): Promise<string> {
  return tracedInvoke<string>("create_commit", { message, amend });
}

export async function rewordCommit(
  commitId: string,
  message: string,
): Promise<string> {
  return tracedInvoke<string>("reword_commit", { commitId, message });
}

/** Preflight for a reword: what gets rewritten, and what would block or fork. */
export async function rewordImpact(commitId: string): Promise<RewordImpact> {
  return tracedInvoke<RewordImpact>("reword_impact", { commitId });
}

export async function getCommitFiles(commitId: string): Promise<FileStatus[]> {
  return tracedInvoke<FileStatus[]>("get_commit_files", { commitId });
}

export async function getCommitFileDiff(
  commitId: string,
  filePath: string,
): Promise<FileDiff> {
  return tracedInvoke<FileDiff>("get_commit_file_diff", { commitId, filePath });
}

export async function getStashes(): Promise<StashInfo[]> {
  return tracedInvoke<StashInfo[]>("get_stashes");
}

export async function stashPush(message?: string): Promise<string> {
  return tracedInvoke<string>("stash_save", { message: message ?? null });
}

export async function stashPop(index: number): Promise<string> {
  return tracedInvoke<string>("stash_pop", { index });
}

export async function stashDrop(index: number): Promise<string> {
  return tracedInvoke<string>("stash_drop", { index });
}

export async function stashApply(index: number): Promise<string> {
  return tracedInvoke<string>("stash_apply", { index });
}

export async function getStashFiles(index: number): Promise<FileStatus[]> {
  return tracedInvoke<FileStatus[]>("get_stash_files", { index });
}

export async function getStashFileDiff(
  index: number,
  filePath: string,
): Promise<FileDiff> {
  return tracedInvoke<FileDiff>("get_stash_file_diff", { index, filePath });
}

export async function getFileBlob(
  filePath: string,
  rev: string | null,
): Promise<string[]> {
  return tracedInvoke<string[]>("get_file_blob", { filePath, rev });
}

export async function getBinaryBlobBase64(
  filePath: string,
  rev: string | null,
): Promise<string | null> {
  return tracedInvoke<string | null>("get_binary_blob_base64", { filePath, rev });
}

/** Object-level diff of a Unity YAML asset; revs follow `getBinaryBlobBase64`. */
export async function getUnityDiff(
  filePath: string,
  oldRev: string | null,
  newRev: string | null,
): Promise<UnityObjectChange[]> {
  return tracedInvoke<UnityObjectChange[]>("get_unity_diff", { filePath, oldRev, newRev });
}

export async function getTags(): Promise<TagInfo[]> {
  return tracedInvoke<TagInfo[]>("get_tags");
}

export async function createTagCmd(
  name: string,
  commit?: string,
  message?: string,
): Promise<string> {
  return tracedInvoke<string>("create_tag", {
    name,
    commit: commit ?? null,
    message: message ?? null,
  });
}

export async function deleteTagCmd(name: string): Promise<string> {
  return tracedInvoke<string>("delete_tag", { name });
}

export async function pushTagCmd(name: string): Promise<string> {
  return tracedInvoke<string>("push_tag", { name });
}

export async function getUndoAction(): Promise<UndoAction> {
  return tracedInvoke<UndoAction>("get_undo_action");
}

export async function undoLast(): Promise<string> {
  return tracedInvoke<string>("undo_last");
}

export async function resolveConflictOurs(filePath: string): Promise<void> {
  return tracedInvoke<void>("resolve_conflict_ours", { filePath });
}

export async function resolveConflictTheirs(filePath: string): Promise<void> {
  return tracedInvoke<void>("resolve_conflict_theirs", { filePath });
}

export async function resetToCommit(
  commitId: string,
  mode: string,
): Promise<string> {
  return tracedInvoke<string>("reset_to_commit", { commitId, mode });
}

export async function cherryPickCommit(commitId: string): Promise<string> {
  return tracedInvoke<string>("cherry_pick", { commitId });
}

export async function rebaseOnto(target: string): Promise<string> {
  return tracedInvoke<string>("rebase_onto", { target });
}

export async function mergeBranch(target: string): Promise<string> {
  return tracedInvoke<string>("merge_branch", { target });
}

export async function getMergeMessage(): Promise<string> {
  return tracedInvoke<string>("get_merge_message");
}

export async function deleteBranch(name: string, force: boolean): Promise<string> {
  return tracedInvoke<string>("delete_branch", { name, force });
}

export async function getConflictState(): Promise<ConflictState> {
  return tracedInvoke<ConflictState>("get_conflict_state");
}

export async function getRebaseProgress(): Promise<RebaseProgress> {
  return tracedInvoke<RebaseProgress>("get_rebase_progress");
}

export async function abortOperation(): Promise<string> {
  return tracedInvoke<string>("abort_operation");
}

export async function continueOperation(
  message?: string,
): Promise<string> {
  return tracedInvoke<string>("continue_operation", { message: message ?? null });
}

// ── Context menu actions (v0.6) ──────────────────────────────────────────────

export async function revertCommit(commitId: string): Promise<string> {
  return tracedInvoke<string>("revert_commit", { commitId });
}

export async function checkoutDetached(commitId: string): Promise<string> {
  return tracedInvoke<string>("checkout_detached", { commitId });
}

export async function createBranchAt(name: string, commitId: string): Promise<void> {
  return tracedInvoke<void>("create_branch_at", { name, commitId });
}

export async function renameBranchCmd(oldName: string, newName: string): Promise<string> {
  return tracedInvoke<string>("rename_branch", { oldName, newName });
}

export async function renameBranchOnRemote(oldName: string, newName: string): Promise<string> {
  return tracedInvoke<string>("rename_branch_on_remote", { oldName, newName });
}

export async function deleteRemoteBranch(remote: string, branch: string): Promise<string> {
  return tracedInvoke<string>("delete_remote_branch", { remote, branch });
}

export async function setUpstream(remoteBranch: string): Promise<string> {
  return tracedInvoke<string>("set_upstream", { remoteBranch });
}

export async function stashPushFiles(paths: string[], message?: string): Promise<string> {
  return tracedInvoke<string>("stash_push_files", { paths, message: message ?? null });
}

export async function showInFolder(filePath: string): Promise<void> {
  return tracedInvoke<void>("show_in_folder", { filePath });
}

export async function openInDefaultEditor(filePath: string): Promise<void> {
  return tracedInvoke<void>("open_in_default_editor", { filePath });
}

export async function deleteFileCmd(filePath: string): Promise<void> {
  return tracedInvoke<void>("delete_file", { filePath });
}

// ── Git identity ─────────────────────────────────────────────────────────────

export async function getGitIdentity(): Promise<GitIdentity> {
  return tracedInvoke<GitIdentity>("get_git_identity");
}

// ── Forge (GitHub / GitLab) ───────────────────────────────────────────────────

export async function getForgeStatus(): Promise<ForgeStatus> {
  return tracedInvoke<ForgeStatus>("get_forge_status");
}

export async function saveForgeToken(host: string, token: string, profileId?: string): Promise<void> {
  return tracedInvoke<void>("save_forge_token", { host, token, profileId });
}

export async function deleteForgeToken(host: string, profileId?: string): Promise<void> {
  return tracedInvoke<void>("delete_forge_token", { host, profileId });
}

export async function checkProfileToken(profileId: string, host: string): Promise<boolean> {
  return tracedInvoke<boolean>("check_profile_token", { profileId, host });
}

export interface TokenInfo {
  token_type: "oauth" | "pat";
  username: string;
  avatar_url: string;
}

export async function getTokenInfo(profileId: string, host: string): Promise<TokenInfo | null> {
  return tracedInvoke<TokenInfo | null>("get_token_info", { profileId, host });
}

export async function searchUserAvatar(email: string): Promise<string | null> {
  return tracedInvoke<string | null>("search_user_avatar", { email });
}

export async function getPrForBranch(branch: string): Promise<PrInfo | null> {
  return tracedInvoke<PrInfo | null>("get_pr_for_branch", { branch });
}

export async function clearPrCache(): Promise<void> {
  return tracedInvoke<void>("clear_pr_cache");
}

export async function listForgeRepos(host: string, profileId?: string): Promise<ForgeRepo[]> {
  return tracedInvoke<ForgeRepo[]>("list_forge_repos", { host, profileId });
}

// ── OAuth ───────────────────────────────────────────────────────────────────

export interface OAuthResult {
  host: string;
  success: boolean;
}

export async function startOAuthFlow(
  provider: "github" | "gitlab" | "bitbucket",
  profileId?: string,
): Promise<OAuthResult> {
  return tracedInvoke<OAuthResult>("start_oauth_flow", { provider, profileId });
}

export async function cancelOAuthFlow(): Promise<void> {
  return tracedInvoke<void>("cancel_oauth_flow");
}

export async function openUrl(url: string): Promise<void> {
  return tracedInvoke<void>("open_url", { url });
}

// ── CI / Pipelines ────────────────────────────────────────────────────────────

export async function getPipelinesForBranch(
  branch?: string | null,
  perPage?: number,
): Promise<Pipeline[]> {
  return tracedInvoke<Pipeline[]>("get_pipelines_for_branch", { branch: branch ?? null, perPage });
}

export async function getPipelineJobs(pipelineId: number): Promise<CiJob[]> {
  return tracedInvoke<CiJob[]>("get_pipeline_jobs", { pipelineId });
}

export async function getCiJobLog(jobId: number): Promise<string> {
  return tracedInvoke<string>("get_ci_job_log", { jobId });
}

// ── LFS ───────────────────────────────────────────────────────────────────────

/** Lightweight check — pure file reads, <1ms. Use at repo open. */
export async function lfsCheckInitialized(): Promise<LfsInfo> {
  return tracedInvoke<LfsInfo>("lfs_check_initialized");
}

/** Full LFS details — spawns git lfs subprocesses, 2-5s. Use on-demand only. */
export async function lfsGetInfo(): Promise<LfsInfo> {
  return tracedInvoke<LfsInfo>("lfs_get_info");
}

export async function lfsInitialize(): Promise<string> {
  return tracedInvoke<string>("lfs_initialize");
}

export async function lfsTrackPattern(pattern: string): Promise<string> {
  return tracedInvoke<string>("lfs_track_pattern", { pattern });
}

export async function lfsUntrackPattern(pattern: string): Promise<string> {
  return tracedInvoke<string>("lfs_untrack_pattern", { pattern });
}

export async function lfsPruneObjects(): Promise<string> {
  return tracedInvoke<string>("lfs_prune_objects");
}

// ── Profiles ────────────────────────────────────────────────────────────────

export async function setActiveProfileCmd(
  profile: ActiveProfileConfig | null,
): Promise<void> {
  return tracedInvoke<void>("set_active_profile", { profile });
}

export async function getActiveProfileCmd(): Promise<ActiveProfileConfig | null> {
  return tracedInvoke<ActiveProfileConfig | null>("get_active_profile");
}

/** Update the background-fetch interval. Pass 0 to disable. */
export async function setFetchInterval(seconds: number): Promise<void> {
  return tracedInvoke<void>("set_fetch_interval", { seconds });
}

/** Unix-millis of the last fetch (manual or background), null if never fetched. */
export async function getLastFetch(): Promise<number | null> {
  return tracedInvoke<number | null>("get_last_fetch");
}

/** Whether the Claude Code CLI is installed (probed once per app run). */
export async function aiAvailable(): Promise<boolean> {
  return tracedInvoke<boolean>("ai_available");
}

/** Ask Claude Code for a commit message describing the staged diff; with
 *  `writeBrief` it also reviews the Change Briefs (agent drafts included)
 *  in the same call.
 *  Without `withBody` the subject alone names the risky intents. */
export async function suggestCommitMessage(
  model: string,
  writeBrief: boolean,
  withBody: boolean,
): Promise<CommitSuggestion> {
  return tracedInvoke<CommitSuggestion>("suggest_commit_message", { model, writeBrief, withBody });
}

/** Agent-written Change Brief drafts for the working tree. */
export async function getWipBriefs(): Promise<WipBriefs> {
  return tracedInvoke<WipBriefs>("get_wip_briefs");
}

/** The Change Brief note on a commit, or null when it has none. */
export async function getCommitBrief(commitId: string): Promise<Brief[] | null> {
  return tracedInvoke<Brief[] | null>("get_commit_brief", { commitId });
}

/** Commit id of every commit with a brief note, to its intents' risk. */
export async function getBriefMarks(): Promise<Record<string, IntentMark[]>> {
  return tracedInvoke<Record<string, IntentMark[]>>("get_brief_marks");
}

/** Have Claude infer a commit's Change Brief from its diff, replacing the
 *  inferred brief that was there, and write every brief's story again. */
export async function generateBrief(model: string, commitId: string): Promise<void> {
  return tracedInvoke<void>("generate_brief", { model, commitId });
}

/** The story the briefs in a commit's note tell, or null. Never calls Claude. */
export async function getCommitStory(commitId: string): Promise<Story | null> {
  return tracedInvoke<Story | null>("get_commit_story", { commitId });
}

/** The story the working changes' drafts tell, placed on the diff as it is
 *  now; null when none tells one or nothing is uncommitted. Never calls Claude. */
export async function getWorktreeStory(): Promise<Story | null> {
  return tracedInvoke<Story | null>("get_worktree_story");
}

/** Store the drafts covering HEAD as its brief note. Call right after a commit. */
export async function attachCommitBrief(): Promise<void> {
  return tracedInvoke<void>("attach_commit_brief");
}

/** Whether this repo shares brief notes with origin (per-clone git config). */
export async function getBriefSync(): Promise<boolean> {
  return tracedInvoke<boolean>("get_brief_sync");
}

export async function setBriefSync(enabled: boolean): Promise<void> {
  return tracedInvoke<void>("set_brief_sync", { enabled });
}

/** Fetch brief notes from origin, and publish ours when `push`. No-op unless opted in. */
export async function syncBriefs(push: boolean): Promise<void> {
  return tracedInvoke<void>("sync_briefs", { push });
}
