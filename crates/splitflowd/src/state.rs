use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use splitflow_coder::AgyQaSpec;
use splitflow_core::{
    AuthGuardAdapter, CoderEngineAdapter, CoderEngineKind, JobSupervisor, LocalVerifierAdapter,
    NotificationHookAdapter, SplitFlowError, SplitFlowResult, WorkspaceManagerAdapter,
    WorktreeContext,
};

use crate::config::DaemonConfig;
use crate::github_tools::GitHubControlPlaneAdapter;
use crate::livekit_tools::LiveKitOpsAdapter;
use crate::railway_tools::RailwayOpsAdapter;
use crate::shutdown::ShutdownHook;

/// Maximum number of active job IDs tracked in memory for shutdown reclamation (`DD-2`).
pub const MAX_ACTIVE_JOBS: usize = 1024;

/// Maximum number of `Mcp-Session-Id -> principal_id` bindings tracked in memory (`DD-4`).
pub const MAX_BOUND_SESSIONS: usize = 256;

/// Pluggable local `Antigravity (agy)` live application QA adapter (`DD-62-1`).
#[async_trait]
pub trait AgyQaVerifierAdapter: Send + Sync {
    fn verifier_name(&self) -> &'static str;
    async fn dispatch_agy_qa(&self, spec: AgyQaSpec) -> SplitFlowResult<String>;
}

/// Local `Ord` key wrapper around `splitflow_core::CoderEngineKind` so `GatewayAdapters`
/// can index coding adapters in a `BTreeMap` without modifying frozen `splitflow-core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoderEngineKey(pub CoderEngineKind);

impl CoderEngineKey {
    fn rank(self) -> u8 {
        match self.0 {
            CoderEngineKind::Agy => 0,
            CoderEngineKind::Claude => 1,
            CoderEngineKind::Codex => 2,
            CoderEngineKind::Custom => 3,
        }
    }
}

impl Ord for CoderEngineKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for CoderEngineKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<CoderEngineKind> for CoderEngineKey {
    fn from(kind: CoderEngineKind) -> Self {
        Self(kind)
    }
}

/// Dependency-injection container for all pluggable SplitFlow adapters (`DD-2`, `DD-34-4`, `DD-62-1`).
pub struct GatewayAdapters {
    pub auth_guard: Arc<dyn AuthGuardAdapter>,
    pub workspace_manager: Arc<dyn WorkspaceManagerAdapter>,
    /// Optional QA-dedicated workspace manager with `workflow_checker_bin: None` (`DD-62-1`).
    pub qa_workspace_manager: Option<Arc<dyn WorkspaceManagerAdapter>>,
    pub probe_verifier: Arc<dyn LocalVerifierAdapter>,
    pub gui_verifier: Arc<dyn LocalVerifierAdapter>,
    pub agy_qa_verifier: Option<Arc<dyn AgyQaVerifierAdapter>>,
    pub coder_engines: BTreeMap<CoderEngineKey, Arc<dyn CoderEngineAdapter>>,
    pub job_supervisor: Arc<dyn JobSupervisor>,
    pub notification_hook: Arc<dyn NotificationHookAdapter>,
    pub shutdown_hook: Option<Arc<dyn ShutdownHook>>,
    pub github_control_plane: Option<Arc<dyn GitHubControlPlaneAdapter>>,
    pub railway_ops: Option<Arc<dyn RailwayOpsAdapter>>,
    pub livekit_ops: Option<Arc<dyn LiveKitOpsAdapter>>,
}

impl GatewayAdapters {
    pub fn coder_engine(&self, kind: CoderEngineKind) -> Option<&Arc<dyn CoderEngineAdapter>> {
        self.coder_engines.get(&CoderEngineKey(kind))
    }

    pub fn qa_workspace_manager(&self) -> &Arc<dyn WorkspaceManagerAdapter> {
        self.qa_workspace_manager
            .as_ref()
            .unwrap_or(&self.workspace_manager)
    }
}

/// Bounded FIFO-evicting `Mcp-Session-Id -> principal_id` registry (`DD-4`).
#[derive(Debug, Default)]
struct SessionPrincipalRegistry {
    order: VecDeque<String>,
    bindings: BTreeMap<String, String>,
}

impl SessionPrincipalRegistry {
    fn verify_existing(&self, session_id: &str, principal_id: &str) -> bool {
        match self.bindings.get(session_id) {
            Some(bound_principal) => bound_principal == principal_id,
            None => true,
        }
    }

    fn bind(&mut self, session_id: String, principal_id: String) {
        if let Some(existing) = self.bindings.get(&session_id) {
            if existing == &principal_id {
                return;
            }
        }
        if !self.bindings.contains_key(&session_id) {
            while self.bindings.len() >= MAX_BOUND_SESSIONS {
                if let Some(oldest) = self.order.pop_front() {
                    self.bindings.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(session_id.clone());
        }
        self.bindings.insert(session_id, principal_id);
    }

    fn unbind(&mut self, session_id: &str) {
        if self.bindings.remove(session_id).is_some() {
            self.order.retain(|id| id != session_id);
        }
    }
}

/// Shared runtime state across Axum HTTP routes, security middleware, and RMCP tool handlers.
pub struct GatewayState {
    pub config: DaemonConfig,
    pub adapters: GatewayAdapters,
    prepared_worktrees: RwLock<BTreeMap<(String, u64), WorktreeContext>>,
    active_jobs: Mutex<BTreeSet<String>>,
    active_worktree_jobs: Mutex<BTreeMap<String, (String, u64)>>,
    qa_repo_locks: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    session_principals: Mutex<SessionPrincipalRegistry>,
}

impl GatewayState {
    pub fn new(config: DaemonConfig, adapters: GatewayAdapters) -> Self {
        Self {
            config,
            adapters,
            prepared_worktrees: RwLock::new(BTreeMap::new()),
            active_jobs: Mutex::new(BTreeSet::new()),
            active_worktree_jobs: Mutex::new(BTreeMap::new()),
            qa_repo_locks: Mutex::new(BTreeMap::new()),
            session_principals: Mutex::new(SessionPrincipalRegistry::default()),
        }
    }

    pub fn qa_repo_mutex(&self, repo: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .qa_repo_locks
            .lock()
            .expect("qa_repo_locks lock poisoned");
        guard
            .entry(repo.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn track_active_job_for_worktree(&self, job_id: String, repo: String, issue_number: u64) {
        self.track_active_job(job_id.clone());
        let mut guard = self
            .active_worktree_jobs
            .lock()
            .expect("active_worktree_jobs lock poisoned");
        guard.insert(job_id, (repo, issue_number));
    }

    pub fn active_jobs_for_worktree(&self, repo: &str, issue_number: u64) -> Vec<String> {
        let guard = self
            .active_worktree_jobs
            .lock()
            .expect("active_worktree_jobs lock poisoned");
        guard
            .iter()
            .filter_map(|(jid, (r, i))| (r == repo && *i == issue_number).then(|| jid.clone()))
            .collect()
    }

    pub fn record_prepared_worktree(&self, ctx: WorktreeContext) {
        let mut guard = self
            .prepared_worktrees
            .write()
            .expect("prepared_worktrees lock poisoned");
        guard.insert((ctx.repo_name.clone(), ctx.issue_number), ctx);
    }

    pub fn remove_prepared_worktree(&self, repo: &str, issue_number: u64) -> Option<WorktreeContext> {
        let mut guard = self
            .prepared_worktrees
            .write()
            .expect("prepared_worktrees lock poisoned");
        guard.remove(&(repo.to_owned(), issue_number))
    }

    pub fn get_prepared_worktree(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> SplitFlowResult<WorktreeContext> {
        let guard = self
            .prepared_worktrees
            .read()
            .expect("prepared_worktrees lock poisoned");
        guard
            .get(&(repo.to_owned(), issue_number))
            .cloned()
            .ok_or_else(|| {
                SplitFlowError::Worktree(format!(
                    "no prepared worktree cached for repo='{repo}' issue={issue_number}; run workspace_prepare first"
                ))
            })
    }

    pub fn track_active_job(&self, job_id: String) {
        let mut guard = self
            .active_jobs
            .lock()
            .expect("active_jobs lock poisoned");
        if guard.len() >= MAX_ACTIVE_JOBS && !guard.contains(&job_id) {
            if let Some(oldest) = guard.iter().next().cloned() {
                guard.remove(&oldest);
            }
        }
        guard.insert(job_id);
    }

    pub fn untrack_active_job(&self, job_id: &str) {
        let mut guard = self
            .active_jobs
            .lock()
            .expect("active_jobs lock poisoned");
        guard.remove(job_id);
        let mut wt_guard = self
            .active_worktree_jobs
            .lock()
            .expect("active_worktree_jobs lock poisoned");
        wt_guard.remove(job_id);
    }

    pub fn drain_active_jobs(&self) -> Vec<String> {
        let mut guard = self
            .active_jobs
            .lock()
            .expect("active_jobs lock poisoned");
        let snapshot: Vec<String> = guard.iter().cloned().collect();
        guard.clear();
        let mut wt_guard = self
            .active_worktree_jobs
            .lock()
            .expect("active_worktree_jobs lock poisoned");
        wt_guard.clear();
        snapshot
    }

    pub fn verify_session_principal(&self, session_id: &str, principal_id: &str) -> bool {
        let guard = self
            .session_principals
            .lock()
            .expect("session_principals lock poisoned");
        guard.verify_existing(session_id, principal_id)
    }

    pub fn bind_session_principal(&self, session_id: String, principal_id: String) {
        let mut guard = self
            .session_principals
            .lock()
            .expect("session_principals lock poisoned");
        guard.bind(session_id, principal_id);
    }

    pub fn unbind_session_principal(&self, session_id: &str) {
        let mut guard = self
            .session_principals
            .lock()
            .expect("session_principals lock poisoned");
        guard.unbind(session_id);
    }
}
