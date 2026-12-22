mod background;
mod commands;
mod error;
mod events;
mod git;
#[cfg(target_os = "macos")]
mod macos_fps;
mod oauth;
mod tracing_setup;
mod watcher;

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use background::BackgroundFetcher;
use git::profile::ActiveProfile;
use git::types::PrInfo;
use watcher::RepoWatcher;

pub struct AppState {
    pub repo_path: Mutex<Option<String>>,
    pub active_profile: Mutex<Option<ActiveProfile>>,
    pub watcher: Mutex<Option<RepoWatcher>>,
    pub fetcher: Mutex<Option<BackgroundFetcher>>,
    /// In-memory cache of branch name → PR info (or None if no open PR).
    /// Cleared on each successful fetch/pull.
    pub pr_cache: Mutex<HashMap<String, Option<PrInfo>>>,
    /// Background-fetch interval in seconds. 0 = disabled.
    /// Shared with the running BackgroundFetcher thread so writes here take
    /// effect within one second without restarting the fetcher.
    pub fetch_interval_secs: Arc<AtomicU64>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_setup::init();

    tauri::Builder::default()
        .plugin(tauri_plugin_sql::Builder::default().build())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            // Config has decorations:true + titleBarStyle:Overlay for macOS
            // traffic lights. On Windows/Linux we disable decorations so the
            // custom HTML titlebar is used instead.
            #[cfg(not(target_os = "macos"))]
            {
                use tauri::Manager;
                let window = app
                    .get_webview_window("main")
                    .expect("main window not found");
                window.set_decorations(false)?;
                // Re-enforce minimum size after disabling decorations — the
                // config value alone is not always honoured on Windows without
                // native chrome. Read it back from the config rather than
                // repeating the numbers, which is how this silently pinned the
                // window to the old 960x600 after tauri.conf.json moved on.
                if let Some(cfg) = app.config().app.windows.first() {
                    if let (Some(w), Some(h)) = (cfg.min_width, cfg.min_height) {
                        window.set_min_size(Some(tauri::LogicalSize::new(w, h)))?;
                    }
                }
            }
            #[cfg(target_os = "macos")]
            {
                use tauri::Manager;
                if let Some(window) = app.get_webview_window("main") {
                    // SAFETY: Tauri hands us its live WKWebView on the main thread.
                    let result = window.with_webview(|wv| unsafe { macos_fps::unlock(wv.inner()) });
                    // An optional tweak must never stop the app from starting.
                    if let Err(e) = result {
                        tracing::warn!("webview stays capped at 60fps: {e}");
                    }
                }
            }
            Ok(())
        })
        .manage(AppState {
            repo_path: Mutex::new(None),
            active_profile: Mutex::new(None),
            watcher: Mutex::new(None),
            fetcher: Mutex::new(None),
            pr_cache: Mutex::new(HashMap::new()),
            // Default 5-minute interval; frontend overrides this from the
            // saved setting (auto_fetch_interval) shortly after startup.
            fetch_interval_secs: Arc::new(AtomicU64::new(300)),
        })
        .invoke_handler(tauri::generate_handler![
            commands::repo::open_repo,
            commands::repo::clone_repo,
            commands::repo::get_commits,
            commands::repo::get_branches,
            commands::repo::get_ref_mru,
            commands::repo::checkout_branch,
            commands::repo::reset_branch_to_remote,
            commands::repo::create_branch,
            commands::repo::fetch_repo,
            commands::repo::pull_repo,
            commands::repo::push_repo,
            commands::repo::force_push_repo,
            commands::repo::get_file_status,
            commands::repo::get_file_diff,
            commands::repo::resolve_conflict_ours,
            commands::repo::resolve_conflict_theirs,
            commands::repo::discard_files,
            commands::repo::discard_all_changes,
            commands::repo::stage_files,
            commands::repo::unstage_files,
            commands::repo::stage_patch,
            commands::repo::unstage_patch,
            commands::repo::get_conflict_contents,
            commands::repo::resolve_conflict_manual,
            commands::repo::create_commit,
            commands::repo::reword_commit,
            commands::repo::reword_impact,
            commands::repo::get_commit_files,
            commands::repo::get_commit_file_diff,
            commands::repo::get_stashes,
            commands::repo::stash_save,
            commands::repo::stash_pop,
            commands::repo::stash_drop,
            commands::repo::stash_apply,
            commands::repo::get_stash_files,
            commands::repo::get_stash_file_diff,
            commands::repo::get_file_blob,
            commands::repo::get_binary_blob_base64,
            commands::repo::get_unity_diff,
            commands::repo::get_tags,
            commands::repo::create_tag,
            commands::repo::delete_tag,
            commands::repo::push_tag,
            commands::repo::get_undo_action,
            commands::repo::undo_last,
            commands::repo::reset_to_commit,
            commands::repo::cherry_pick,
            commands::repo::rebase_onto,
            commands::repo::merge_branch,
            commands::repo::get_merge_message,
            commands::repo::delete_branch,
            commands::repo::get_conflict_state,
            commands::repo::get_rebase_progress,
            commands::repo::abort_operation,
            commands::repo::continue_operation,
            // Context menu actions (v0.6)
            commands::repo::revert_commit,
            commands::repo::checkout_detached,
            commands::repo::create_branch_at,
            commands::repo::rename_branch,
            commands::repo::rename_branch_on_remote,
            commands::repo::delete_remote_branch,
            commands::repo::set_upstream,
            commands::repo::stash_push_files,
            commands::repo::show_in_folder,
            commands::repo::open_in_default_editor,
            commands::repo::delete_file,
            commands::repo::get_git_identity,
            // Forge (GitHub / GitLab)
            commands::forge::get_forge_status,
            commands::forge::save_forge_token,
            commands::forge::delete_forge_token,
            commands::forge::check_profile_token,
            commands::forge::get_token_info,
            commands::forge::search_user_avatar,
            commands::forge::get_pr_for_branch,
            commands::forge::clear_pr_cache,
            commands::forge::list_forge_repos,
            commands::forge::get_pipelines_for_branch,
            commands::forge::get_pipeline_jobs,
            commands::forge::get_ci_job_log,
            commands::forge::start_oauth_flow,
            commands::forge::cancel_oauth_flow,
            commands::forge::open_url,
            // Worktrees
            commands::worktree::list_worktrees,
            commands::worktree::suggest_worktree_path,
            commands::worktree::add_worktree,
            commands::worktree::remove_worktree,
            commands::worktree::prune_worktrees,
            commands::worktree::show_worktree_in_folder,
            // Profiles
            commands::profile::set_active_profile,
            commands::profile::get_active_profile,
            // LFS
            commands::lfs::lfs_check_initialized,
            commands::lfs::lfs_get_info,
            commands::lfs::lfs_initialize,
            commands::lfs::lfs_track_pattern,
            commands::lfs::lfs_untrack_pattern,
            commands::lfs::lfs_prune_objects,
            commands::repo::set_fetch_interval,
            commands::repo::get_last_fetch,
            // AI
            commands::ai::ai_available,
            commands::ai::suggest_commit_message,
            // Change Brief
            commands::brief::get_wip_briefs,
            commands::brief::get_commit_brief,
            commands::brief::attach_commit_brief,
            commands::brief::get_brief_marks,
            commands::ai::generate_brief,
            commands::brief::get_brief_sync,
            commands::brief::set_brief_sync,
            commands::brief::sync_briefs,
            // Change stories
            commands::story::get_commit_story,
            commands::story::get_worktree_story,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
