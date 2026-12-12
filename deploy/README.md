# SplitFlow macOS Deployment Guide

Five-minute setup to expose your local macOS `splitflowd` Streamable HTTP MCP daemon securely to mobile/web Gemini Custom MCP clients.

## 1. Configure `.env` & Run `splitflowd doctor`

Copy `.env.example` to `~/.splitflow/.env`, fill in your GitHub OAuth App credentials, `SPLITFLOW_ALLOWED_GITHUB_USERS`, `SPLITFLOW_ALLOWED_REDIRECT_URIS`, `SPLITFLOW_JWT_SIGNING_SECRET` (>= 32 bytes), and `SPLITFLOW_REPO_ROOTS`.

### Optional: Single-MCP Mode (Built-in Slim `gh_*` GitHub Tools)

To run the full SplitFlow workflow in mobile/web Gemini with **only** `@Splitflowd` (no separate GitHub MCP required):

1. Authenticate the local GitHub CLI on your Mac and verify it is logged in:
   ```bash
   gh auth status
   ```
2. Enable Channel 0 in `~/.splitflow/.env`:
   ```dotenv
   SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true
   SPLITFLOW_GH_BIN=/opt/homebrew/bin/gh   # or `gh` if on launchd PATH
   # Optional: restrict gh_* operations to specific owners/orgs (defaults to SPLITFLOW_ALLOWED_GITHUB_USERS)
   SPLITFLOW_ALLOWED_GITHUB_OWNERS=your-github-username
   SPLITFLOW_GITHUB_DEFAULT_OWNER=your-github-username
   ```
3. `splitflowd` automatically injects concise 5-stage workflow instructions during MCP `initialize` and supports server-side long-polling via `poll_job(job_id, wait_seconds=20)` (`0..=30`s) to eliminate empty polling turns.

Verify local security invariants and toolchains (including `gh` when built-in GitHub tools are enabled) before starting:

```bash
splitflowd doctor --env-file ~/.splitflow/.env --offline
# Machine-readable output:
splitflowd doctor --env-file ~/.splitflow/.env --json --offline
```

## 2. Generate & Load macOS `launchd` LaunchAgent

`splitflowd print-launchd` prints an XML-escaped plist to `stdout` by default and never touches `/Library/LaunchDaemons` automatically.

```bash
mkdir -p ~/Library/Logs/splitflow
splitflowd print-launchd \
  --env-file "$HOME/.splitflow/.env" \
  --caffeinate \
  --output "$HOME/Library/LaunchAgents/com.splitflow.daemon.plist"

launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.splitflow.daemon.plist"
launchctl kickstart -k "gui/$(id -u)/com.splitflow.daemon"
```

See [com.splitflow.daemon.plist.example](./launchd/com.splitflow.daemon.plist.example) for a static reference template.

## 3. Expose `127.0.0.1:8765` via HTTPS Tunnel

`splitflowd` strictly binds to loopback (`127.0.0.1:8765`). Choose one HTTPS tunnel:

### Option A — Tailscale Funnel (Zero Domain)

> **Note (macOS Tailscale version)**: Ensure Tailscale is **v1.102.2 or newer** (e.g. `tailscale version`). Tailscale `v1.102.1` has an upstream bug (`peerapi: ingress: denied; no ingress cap`) that breaks Funnel TLS handshakes from the public internet.

```bash
./deploy/tunnels/tailscale-funnel.sh
./deploy/tunnels/tailscale-funnel.sh --status
```

### Option B — Cloudflare Named Tunnel (Custom Domain)

Copy [cloudflared-config.yml.example](./tunnels/cloudflared-config.yml.example) to `~/.cloudflared/config.yml`, fill in your tunnel UUID and hostname, and run:

```bash
cloudflared tunnel run splitflow
```

## 4. Register in Mobile/Web Gemini Custom MCP

1. Create a GitHub OAuth App at `https://github.com/settings/applications/new` with:
   - **Homepage URL**: `https://<your-host>`
   - **Authorization callback URL**: `https://<your-host>/oauth/callback`
   Copy the generated **Client ID** and **Client Secret** into `~/.splitflow/.env` (`GITHUB_OAUTH_CLIENT_ID` / `GITHUB_OAUTH_CLIENT_SECRET`).
2. In Gemini (`https://gemini.google.com`) → **Connected Apps / Custom MCP**:
   - **MCP Server URL**: `https://<your-host>/mcp` (must include the `/mcp` suffix).
   - Expand **Other settings**:
     - **OAuth Client ID**: any non-empty identifier (e.g. `gemini-mobile`).
     - **OAuth Client Secret**: any non-empty placeholder (e.g. `gemini-secret`).
     - Click **Copy Redirect URI** and add that exact URI to `SPLITFLOW_ALLOWED_REDIRECT_URIS` in `~/.splitflow/.env`, then restart `splitflowd` (`launchctl kickstart -k "gui/$(id -u)/com.splitflow.daemon"`).
3. Run `splitflowd doctor --env-file ~/.splitflow/.env` (online) to verify `https://<your-host>/.well-known/oauth-protected-resource` returns `200 OK`.
4. Click **Next / Connect**, approve the SplitFlow consent screen, and sign in with your allowlisted GitHub account.
