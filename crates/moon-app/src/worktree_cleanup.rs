//! Auto-cleanup of IDE-managed worktrees when their GitHub pull request
//! transitions from open to merged or closed.
//!
//! Only acts on PRs we observed open at least once (persisted in
//! `WorkspaceSession::worktree_open_prs`, so overnight merges/closes
//! still clean up on next launch). PRs that were already closed or
//! merged when first seen are never touched.
//!
//! Safety guards: never removes a worktree with an active/awaiting
//! coder session, uncommitted/untracked files, or unpushed local
//! commits. Always runs `coder_discard_worktree(..., force = false)`
//! and keeps the local git branch.

use std::collections::{BTreeMap, HashMap};

use camino::Utf8Path;
use moon_core::forge::{detect_forge_remote, ForgeKind};
use moon_core::inbox::{self, WorktreePrQuery, WorktreePrStatus};
use moon_core::session as core_session;
use moon_protocol::git::{GitBranchInfo, GitFileStatus};
use moon_protocol::inbox::InboxItemState;
use moon_protocol::session::WorktreeTrackedPr;
use moon_protocol::workspace::FolderOrigin;

use crate::AppCore;

/// Serialises concurrent cleanup passes (e.g. a `pr_act` merge racing
/// with a background `inbox_fetch` poll) so they don't interleave
/// `session.json` writes or `git worktree remove` calls.
static RECONCILE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorktreeDecision {
	Track(WorktreeTrackedPr),
	Cleanup {
		pr_number: u32,
		state: InboxItemState,
		head_sha: String,
	},
	Keep,
}

fn decide_worktree_action(
	tracked: Option<&WorktreeTrackedPr>,
	status: &WorktreePrStatus,
	repo: &str,
	branch: &str,
) -> WorktreeDecision {
	if let Some(number) = status.open_pr {
		return WorktreeDecision::Track(WorktreeTrackedPr {
			repo: repo.to_owned(),
			branch: branch.to_owned(),
			number,
		});
	}
	let Some(prev) = tracked.filter(|t| t.repo == repo && t.branch == branch) else {
		// Never saw an open PR for this `(repo, branch)` — either no PR
		// exists yet, or it was already closed/merged before we ever saw it.
		return WorktreeDecision::Keep;
	};
	let Some(current) = &status.tracked else {
		// Transient error reading the tracked PR; keep tracking it.
		return WorktreeDecision::Keep;
	};
	if current.number != prev.number {
		return WorktreeDecision::Keep;
	}
	match current.state {
		InboxItemState::Merged | InboxItemState::Closed => WorktreeDecision::Cleanup {
			pr_number: current.number,
			state: current.state,
			head_sha: current.head_sha.clone(),
		},
		InboxItemState::Open | InboxItemState::Draft => WorktreeDecision::Keep,
	}
}

/// True when the worktree's local `HEAD` has no commits beyond what the
/// PR (or its tracked upstream) already holds.
fn has_no_unpushed_commits(branch_info: &GitBranchInfo, pr_head_sha: &str) -> bool {
	if !pr_head_sha.is_empty() {
		if let Some(short) = branch_info.head_short_sha.as_deref() {
			if short.len() >= 7
				&& pr_head_sha
					.get(..short.len())
					.is_some_and(|prefix| prefix.eq_ignore_ascii_case(short))
			{
				return true;
			}
		}
	}
	branch_info.upstream_tracked && !branch_info.upstream_foreign && branch_info.ahead == 0
}

struct BoundWorktree {
	path: String,
	parent_path: String,
	branch: String,
}

async fn resolve_github_repos(parent_paths: Vec<String>) -> HashMap<String, String> {
	tokio::task::spawn_blocking(move || {
		let mut repos = HashMap::new();
		for parent_path in parent_paths {
			if repos.contains_key(&parent_path) {
				continue;
			}
			let Some(remote) = detect_forge_remote(Utf8Path::new(&parent_path)) else {
				continue;
			};
			if remote.kind == ForgeKind::GitHub {
				repos.insert(parent_path, remote.owner_repo);
			}
		}
		repos
	})
	.await
	.unwrap_or_default()
}

/// Observe open PRs on bound worktrees and close any clean worktree
/// whose previously-open PR has since been merged or closed.
pub async fn reconcile_worktree_prs(app: &AppCore) {
	let Some(workspace_id) = app.workspace_id().map(str::to_owned) else {
		return;
	};
	let _guard = RECONCILE_LOCK.lock().await;

	let worktrees: Vec<BoundWorktree> = app
		.workspaces
		.folders()
		.await
		.into_iter()
		.filter_map(|entry| match &entry.folder.origin {
			FolderOrigin::Worktree { parent_path, branch } => Some(BoundWorktree {
				path: entry.folder.path.clone(),
				parent_path: parent_path.clone(),
				branch: branch.clone(),
			}),
			FolderOrigin::UserPicked => None,
		})
		.collect();

	let original = match core_session::load(&app.workspaces_dir, &workspace_id).await {
		Ok(session) => session.worktree_open_prs,
		Err(err) => {
			tracing::debug!(error = %err, "worktree_cleanup: failed to load session.json");
			return;
		}
	};

	let mut tracked = original.clone();
	// Drop entries for worktrees that are no longer bound or switched branches.
	let live_branches: HashMap<&str, &str> = worktrees
		.iter()
		.map(|wt| (wt.path.as_str(), wt.branch.as_str()))
		.collect();
	tracked.retain(|path, pr| live_branches.get(path.as_str()).is_some_and(|b| *b == pr.branch));

	let parent_paths: Vec<String> = worktrees.iter().map(|wt| wt.parent_path.clone()).collect();
	let repos_by_parent = resolve_github_repos(parent_paths).await;

	let mut queries = Vec::new();
	let mut meta_by_path: HashMap<String, (String, String, String)> = HashMap::new();
	for wt in &worktrees {
		let Some(repo) = repos_by_parent.get(&wt.parent_path) else {
			continue;
		};
		let tracked_number = tracked
			.get(&wt.path)
			.filter(|t| t.repo == *repo && t.branch == wt.branch)
			.map(|t| t.number);
		queries.push(WorktreePrQuery {
			worktree_path: wt.path.clone(),
			repo: repo.clone(),
			branch: wt.branch.clone(),
			tracked_number,
		});
		meta_by_path.insert(
			wt.path.clone(),
			(wt.parent_path.clone(), repo.clone(), wt.branch.clone()),
		);
	}

	let mut removed_notify_folder: Option<String> = None;
	if !queries.is_empty() {
		match inbox::fetch_worktree_prs(&queries).await {
			Ok(statuses) => {
				for status in statuses {
					let Some((parent_path, repo, branch)) = meta_by_path.get(&status.worktree_path) else {
						continue;
					};
					let decision = decide_worktree_action(tracked.get(&status.worktree_path), &status, repo, branch);
					match decision {
						WorktreeDecision::Track(entry) => {
							tracked.insert(status.worktree_path.clone(), entry);
						}
						WorktreeDecision::Cleanup {
							pr_number,
							state,
							head_sha,
						} => {
							if try_cleanup_worktree(app, &status.worktree_path, branch, pr_number, state, &head_sha).await {
								tracked.remove(&status.worktree_path);
								removed_notify_folder.get_or_insert_with(|| parent_path.clone());
							}
						}
						WorktreeDecision::Keep => {}
					}
				}
			}
			Err(err) => {
				tracing::debug!(error = ?err, "worktree_cleanup: gh query failed; keeping tracked state");
			}
		}
	}

	if tracked != original {
		persist_tracked_prs(app, &workspace_id, tracked).await;
	}
	if let Some(folder) = removed_notify_folder {
		app.coder.announce_workspace_folders_changed(&folder);
	}
}

/// Record an open PR we just read (from `pr_detail` / `pr_current`)
/// against any bound worktree of that repository on `detail.head_ref`,
/// without an extra `gh` round-trip. Ensures an immediate Merge / Close
/// click in a PR tab already knows the PR was open.
pub async fn record_open_pr(app: &AppCore, folder_path: &str, detail: &moon_protocol::review::PullRequestDetail) {
	if detail.is_cross_repository || !matches!(detail.state, InboxItemState::Open | InboxItemState::Draft) {
		return;
	}
	let Some(workspace_id) = app.workspace_id().map(str::to_owned) else {
		return;
	};
	let project_path = match app.workspaces.folder_for_path(folder_path).await {
		Some(entry) => match &entry.folder.origin {
			FolderOrigin::Worktree { parent_path, .. } => parent_path.clone(),
			FolderOrigin::UserPicked => entry.folder.path.clone(),
		},
		None => return,
	};
	let matching_worktrees: Vec<String> = app
		.workspaces
		.folders()
		.await
		.into_iter()
		.filter_map(|entry| match &entry.folder.origin {
			FolderOrigin::Worktree { parent_path, branch } if *parent_path == project_path && *branch == detail.head_ref => {
				Some(entry.folder.path.clone())
			}
			_ => None,
		})
		.collect();
	if matching_worktrees.is_empty() {
		return;
	}
	let repos = resolve_github_repos(vec![project_path.clone()]).await;
	let Some(repo) = repos.get(&project_path).cloned() else {
		return;
	};
	let _guard = RECONCILE_LOCK.lock().await;
	let mut session = match core_session::load(&app.workspaces_dir, &workspace_id).await {
		Ok(session) => session,
		Err(_) => return,
	};
	let mut changed = false;
	for wt_path in matching_worktrees {
		let entry = WorktreeTrackedPr {
			repo: repo.clone(),
			branch: detail.head_ref.clone(),
			number: detail.number,
		};
		if session.worktree_open_prs.get(&wt_path) != Some(&entry) {
			session.worktree_open_prs.insert(wt_path, entry);
			changed = true;
		}
	}
	if changed {
		if let Err(err) = core_session::save(&app.workspaces_dir, &workspace_id, &session).await {
			tracing::warn!(error = %err, "worktree_cleanup: failed to save session.json");
		}
	}
}

async fn try_cleanup_worktree(
	app: &AppCore,
	worktree_path: &str,
	expected_branch: &str,
	pr_number: u32,
	state: InboxItemState,
	pr_head_sha: &str,
) -> bool {
	let Some(entry) = app.workspaces.folder_for_path(worktree_path).await else {
		return false;
	};
	let FolderOrigin::Worktree { branch, .. } = &entry.folder.origin else {
		return false;
	};
	if branch != expected_branch {
		return false;
	}
	if app.coder.has_active_session_for_worktree(worktree_path).await {
		tracing::debug!(
			worktree = %worktree_path,
			pr = pr_number,
			"worktree_cleanup: skipping auto-close while a coder session is active"
		);
		return false;
	}
	match entry.host.git_status_entries(&[]).await {
		Ok(entries) if entries.iter().all(|e| e.status == GitFileStatus::Ignored) => {}
		Ok(entries) => {
			let dirty_count = entries.iter().filter(|e| e.status != GitFileStatus::Ignored).count();
			tracing::debug!(
				worktree = %worktree_path,
				pr = pr_number,
				dirty_count,
				"worktree_cleanup: skipping auto-close because worktree has uncommitted or untracked changes"
			);
			return false;
		}
		Err(err) => {
			tracing::debug!(worktree = %worktree_path, error = %err, "worktree_cleanup: git_status_entries failed");
			return false;
		}
	}
	match entry.host.git_branch().await {
		Ok(info) => {
			if info.name.as_deref() != Some(expected_branch) || !has_no_unpushed_commits(&info, pr_head_sha) {
				tracing::debug!(
					worktree = %worktree_path,
					pr = pr_number,
					"worktree_cleanup: skipping auto-close because HEAD differs from PR head / has unpushed commits"
				);
				return false;
			}
		}
		Err(err) => {
			tracing::debug!(worktree = %worktree_path, error = %err, "worktree_cleanup: git_branch failed");
			return false;
		}
	}

	match crate::coder::coder_discard_worktree(app, worktree_path.to_owned(), false).await {
		Ok(_) => {
			let verb = match state {
				InboxItemState::Merged => "merged",
				InboxItemState::Closed => "closed",
				_ => "ended",
			};
			tracing::info!(
				worktree = %worktree_path,
				branch = %expected_branch,
				pr = pr_number,
				state = verb,
				"worktree_cleanup: auto-closed worktree after PR was {verb}"
			);
			app.logs.emit(
				"workspace",
				moon_core::logs::LogLevel::Info,
				format!("Auto-closed worktree {expected_branch} (PR #{pr_number} {verb})"),
			);
			true
		}
		Err(err) => {
			tracing::debug!(
				worktree = %worktree_path,
				pr = pr_number,
				error = %err,
				"worktree_cleanup: discard refused; leaving worktree open"
			);
			false
		}
	}
}

async fn persist_tracked_prs(app: &AppCore, workspace_id: &str, tracked: BTreeMap<String, WorktreeTrackedPr>) {
	let mut session = match core_session::load(&app.workspaces_dir, workspace_id).await {
		Ok(session) => session,
		Err(err) => {
			tracing::warn!(error = %err, "worktree_cleanup: failed to reload session.json for save");
			return;
		}
	};
	session.worktree_open_prs = tracked;
	if let Err(err) = core_session::save(&app.workspaces_dir, workspace_id, &session).await {
		tracing::warn!(error = %err, "worktree_cleanup: failed to save session.json");
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use moon_core::inbox::TrackedPrStatus;

	fn tracked(number: u32) -> WorktreeTrackedPr {
		WorktreeTrackedPr {
			repo: "acme/app".into(),
			branch: "moon/fix".into(),
			number,
		}
	}

	#[test]
	fn already_merged_or_closed_pr_never_triggers_cleanup() {
		let status = WorktreePrStatus {
			worktree_path: "/wt/fix".into(),
			open_pr: None,
			tracked: None,
		};
		assert_eq!(
			decide_worktree_action(None, &status, "acme/app", "moon/fix"),
			WorktreeDecision::Keep
		);
	}

	#[test]
	fn seeing_an_open_pr_tracks_it() {
		let status = WorktreePrStatus {
			worktree_path: "/wt/fix".into(),
			open_pr: Some(12),
			tracked: None,
		};
		assert_eq!(
			decide_worktree_action(None, &status, "acme/app", "moon/fix"),
			WorktreeDecision::Track(tracked(12))
		);
	}

	#[test]
	fn tracked_pr_transitioning_to_merged_or_closed_triggers_cleanup() {
		for state in [InboxItemState::Merged, InboxItemState::Closed] {
			let status = WorktreePrStatus {
				worktree_path: "/wt/fix".into(),
				open_pr: None,
				tracked: Some(TrackedPrStatus {
					number: 12,
					state,
					head_sha: "deadbeef123456".into(),
				}),
			};
			assert_eq!(
				decide_worktree_action(Some(&tracked(12)), &status, "acme/app", "moon/fix"),
				WorktreeDecision::Cleanup {
					pr_number: 12,
					state,
					head_sha: "deadbeef123456".into(),
				}
			);
		}
	}

	#[test]
	fn reopened_or_replacement_open_pr_cancels_cleanup_and_updates_tracking() {
		let status = WorktreePrStatus {
			worktree_path: "/wt/fix".into(),
			open_pr: Some(99),
			tracked: Some(TrackedPrStatus {
				number: 12,
				state: InboxItemState::Closed,
				head_sha: "deadbeef123456".into(),
			}),
		};
		assert_eq!(
			decide_worktree_action(Some(&tracked(12)), &status, "acme/app", "moon/fix"),
			WorktreeDecision::Track(tracked(99))
		);
	}

	#[test]
	fn transient_missing_tracked_status_keeps_worktree() {
		let status = WorktreePrStatus {
			worktree_path: "/wt/fix".into(),
			open_pr: None,
			tracked: None,
		};
		assert_eq!(
			decide_worktree_action(Some(&tracked(12)), &status, "acme/app", "moon/fix"),
			WorktreeDecision::Keep
		);
	}

	#[test]
	fn unpushed_commit_guard_matches_pr_head_or_synced_upstream() {
		let matching_sha = GitBranchInfo {
			name: Some("moon/fix".into()),
			head_short_sha: Some("deadbee".into()),
			has_upstream: false,
			upstream_tracked: false,
			upstream_foreign: false,
			ahead: 0,
			..Default::default()
		};
		assert!(has_no_unpushed_commits(&matching_sha, "deadbeef00112233"));

		let diverged_after_merge = GitBranchInfo {
			name: Some("moon/fix".into()),
			head_short_sha: Some("1111111".into()),
			has_upstream: false,
			upstream_tracked: false,
			upstream_foreign: false,
			ahead: 0,
			..Default::default()
		};
		assert!(!has_no_unpushed_commits(&diverged_after_merge, "deadbeef00112233"));

		let synced_upstream = GitBranchInfo {
			name: Some("moon/fix".into()),
			head_short_sha: Some("1111111".into()),
			has_upstream: true,
			upstream_tracked: true,
			upstream_foreign: false,
			ahead: 0,
			..Default::default()
		};
		assert!(has_no_unpushed_commits(&synced_upstream, "deadbeef00112233"));

		let ahead_upstream = GitBranchInfo {
			ahead: 1,
			..synced_upstream
		};
		assert!(!has_no_unpushed_commits(&ahead_upstream, "deadbeef00112233"));
	}

	fn git(cwd: &std::path::Path, args: &[&str]) -> String {
		let out = std::process::Command::new("git")
			.arg("-C")
			.arg(cwd)
			.args(args)
			.output()
			.expect("git should run");
		assert!(
			out.status.success(),
			"git {args:?} failed: {}",
			String::from_utf8_lossy(&out.stderr)
		);
		String::from_utf8_lossy(&out.stdout).trim().to_owned()
	}

	struct NoEvents;
	impl crate::EventSink for NoEvents {
		fn emit(&self, _event: &str, _payload: serde_json::Value) {}
	}

	#[tokio::test]
	async fn try_cleanup_worktree_guards_dirty_and_unpushed_and_removes_clean() {
		let repo = tempfile::tempdir().unwrap();
		let root = repo.path().canonicalize().unwrap();
		git(&root, &["init", "-q", "-b", "main"]);
		git(&root, &["config", "user.email", "a@example.com"]);
		git(&root, &["config", "user.name", "A"]);
		std::fs::write(root.join("README.md"), "hi\n").unwrap();
		std::fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
		git(&root, &["add", "."]);
		git(&root, &["commit", "-q", "-m", "initial"]);

		let wt_dir = root.join(".worktrees/moon-fix");
		std::fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
		git(
			&root,
			&["worktree", "add", "-q", "-b", "moon/fix", wt_dir.to_str().unwrap()],
		);
		let wt_canon = wt_dir.canonicalize().unwrap();
		let pr_sha = git(&wt_canon, &["rev-parse", "HEAD"]);

		let (app, _data) = crate::tests::app_with_events(std::sync::Arc::new(NoEvents));
		let project = root.to_str().unwrap().to_owned();
		let wt_path = wt_canon.to_str().unwrap().to_owned();
		app.workspaces.add_folder(project.clone().into()).await.unwrap();
		app
			.workspaces
			.add_worktree_folder(wt_path.clone().into(), project.clone(), "moon/fix".into())
			.await
			.unwrap();

		// 1. Dirty worktree is refused.
		std::fs::write(wt_canon.join("untracked.txt"), "wip\n").unwrap();
		assert!(
			!try_cleanup_worktree(&app, &wt_path, "moon/fix", 42, InboxItemState::Merged, &pr_sha).await,
			"dirty worktree must not be auto-closed"
		);
		assert!(app.workspaces.folder_for_path(&wt_path).await.is_some());
		std::fs::remove_file(wt_canon.join("untracked.txt")).unwrap();

		// 2. Unpushed local commit (HEAD != PR head) is refused.
		assert!(
			!try_cleanup_worktree(
				&app,
				&wt_path,
				"moon/fix",
				42,
				InboxItemState::Closed,
				"0000000000000000000000000000000000000000",
			)
			.await,
			"worktree with diverged HEAD must not be auto-closed"
		);
		assert!(app.workspaces.folder_for_path(&wt_path).await.is_some());

		// 3. Gitignored files (e.g. node_modules/) do not count as dirty;
		// clean worktree matching PR head is closed and unbound, keeping its branch.
		std::fs::create_dir_all(wt_canon.join("node_modules/pkg")).unwrap();
		std::fs::write(wt_canon.join("node_modules/pkg/index.js"), "module.exports = 1;\n").unwrap();
		assert!(
			try_cleanup_worktree(&app, &wt_path, "moon/fix", 42, InboxItemState::Merged, &pr_sha).await,
			"clean worktree with gitignored files matching PR head should auto-close"
		);
		assert!(app.workspaces.folder_for_path(&wt_path).await.is_none());
		assert!(!wt_canon.exists());
		let branches = git(&root, &["branch", "--list", "moon/fix"]);
		assert!(branches.contains("moon/fix"), "local branch must be kept");
	}
}
