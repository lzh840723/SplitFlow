"""SplitFlow Pluggable Interfaces & Adapter Contracts.

This module defines the clean protocol boundaries between the SplitFlow MCP
orchestrator core and user-selectable implementations (Ingress/Auth, Workspace
Isolation, Zero-Agy-Token Local Verification, Focused Coding CLI, and Notifications).
"""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any, Mapping, Protocol, Sequence


class JobStatus(str, Enum):
    """Lifecycle states for asynchronous local execution jobs."""

    QUEUED = "QUEUED"
    RUNNING = "RUNNING"
    SUCCEEDED = "SUCCEEDED"
    FAILED = "FAILED"
    STOPPED = "STOPPED"
    TIMED_OUT = "TIMED_OUT"


class AppRuntimeKind(str, Enum):
    """Target host runtime kind for real-host integration smoke tests."""

    ELECTRON = "electron"
    WEB = "web"
    BACKEND_SERVICE = "backend_service"
    CLI = "cli"


@dataclass(frozen=True)
class WorktreeContext:
    """Isolated Git worktree identity bound to a specific repository and issue."""

    repo_name: str
    issue_number: int
    branch_name: str
    worktree_path: Path
    base_commit: str
    head_commit: str


@dataclass(frozen=True)
class CoderTaskSpec:
    """Frozen coding contract passed to the pure coding engine (e.g., agy -p)."""

    worktree: WorktreeContext
    spec_path: str
    allowed_paths: Sequence[str]
    instruction: str
    test_commands: Sequence[Sequence[str]] = field(default_factory=tuple)
    model_hint: str | None = None
    effort_hint: str | None = None
    max_runtime_seconds: int = 900


@dataclass(frozen=True)
class IntegrationProbeSpec:
    """Specification for 0-Agy-token local integration & UI verification."""

    worktree: WorktreeContext
    runtime_kind: AppRuntimeKind
    start_command: Sequence[str] | None = None
    target_url_or_entry: str | None = None
    routes_or_scenarios: Sequence[str] = field(default_factory=tuple)
    capture_screenshots: bool = True
    fail_on_console_error: bool = True
    timeout_seconds: int = 180


@dataclass(frozen=True)
class JobSnapshot:
    """Non-blocking status snapshot returned to the Cloud Brain via poll_job."""

    job_id: str
    channel: str
    engine: str
    status: JobStatus
    started_at: str
    finished_at: str | None = None
    exit_code: int | None = None
    modified_files: Sequence[str] = field(default_factory=tuple)
    screenshot_paths: Sequence[str] = field(default_factory=tuple)
    uncaught_exceptions: Sequence[str] = field(default_factory=tuple)
    console_errors: Sequence[str] = field(default_factory=tuple)
    log_tail: Sequence[str] = field(default_factory=tuple)
    metadata: Mapping[str, Any] = field(default_factory=dict)


# ==============================================================================
# 1. Authentication Guard Interface (OAuth 2.1 / Single-User Allowlist)
# ==============================================================================
class AuthGuardAdapter(Protocol):
    """Validates incoming Streamable HTTP MCP requests from remote AI apps."""

    async def verify_bearer_token(self, token: str) -> str:
        """Return the authenticated principal ID if valid & allowlisted; raise PermissionError otherwise."""
        ...

    def oauth_protected_resource_metadata(self, public_base_url: str) -> Mapping[str, Any]:
        """Return RFC 9728 / OAuth 2.1 metadata required by remote MCP clients."""
        ...


# ==============================================================================
# 2. Deterministic Workspace & Gate Interface (Channel 1 — 0 Token)
# ==============================================================================
class WorkspaceManagerAdapter(Protocol):
    """Manages sibling git worktrees, lockfile installs, and deterministic gates."""

    async def prepare(
        self,
        repo_name: str,
        issue_number: int,
        branch_name: str,
        install_deps: bool = True,
    ) -> WorktreeContext:
        """Fetch remote branch and create/reset an isolated worktree outside the main tree."""
        ...

    async def inspect(self, repo_name: str, issue_number: int | None = None) -> Mapping[str, Any]:
        """Read-only inspection of active worktrees, git status, diff stats, and recent logs."""
        ...

    async def cleanup(self, repo_name: str, issue_number: int, sync_main: bool = True) -> Mapping[str, Any]:
        """Remove the temporary issue worktree/branch safely after PR merge and fast-forward main."""
        ...


# ==============================================================================
# 3. Local Integration Verifier & Gemini GUI Bridge Interface (Channel 2 — 0 Agy Token)
# ==============================================================================
class LocalVerifierAdapter(Protocol):
    """Executes real-host integration tests or bridges to local Gemini for macOS."""

    @property
    def verifier_name(self) -> str:
        """Identifier such as 'cdp_probe' or 'macos_gemini_gui'."""
        ...

    async def dispatch_probe(self, spec: IntegrationProbeSpec) -> str:
        """Start an asynchronous real-host verification run and immediately return job_id."""
        ...


# ==============================================================================
# 4. Focused Headless Coding Engine Interface (Channel 3 — Controlled Quota)
# ==============================================================================
class CoderEngineAdapter(Protocol):
    """Wraps headless CLI coding agents (default: Antigravity `agy -p`)."""

    @property
    def engine_name(self) -> str:
        """Identifier such as 'agy', 'claude', or 'codex'."""
        ...

    async def dispatch_coding(self, spec: CoderTaskSpec) -> str:
        """Launch headless coding subprocess bound to worktree & allowed_paths; return job_id."""
        ...


# ==============================================================================
# 5. Async Job Supervisor & Optional Notification Hook
# ==============================================================================
class JobSupervisorProtocol(Protocol):
    """Tracks background subprocesses, parses JSON event streams, and enforces kill-switches."""

    async def poll(self, job_id: str, tail_lines: int = 40) -> JobSnapshot:
        """Return current non-blocking status and log tail for job_id."""
        ...

    async def stop(self, job_id: str, reason: str = "user_requested") -> JobSnapshot:
        """Send SIGTERM/SIGKILL to the job's process group and clean up child servers."""
        ...


class NotificationHookAdapter(Protocol):
    """Optional push notification hook when a long-running local job finishes."""

    async def notify_job_completed(self, snapshot: JobSnapshot) -> None:
        """Push completion summary to webhook, LINE Messaging API, Telegram, etc."""
        ...
