# SplitFlow macOS Deployment Guide

Five-minute setup to expose your local macOS `splitflowd` Streamable HTTP MCP daemon securely to mobile/web Gemini Custom MCP clients.

## 1. Configure `.env` & Run `splitflowd doctor`

Copy `.env.example` to `~/.splitflow/.env`, fill in your GitHub OAuth App credentials, `SPLITFLOW_ALLOWED_GITHUB_USERS`, `SPLITFLOW_ALLOWED_REDIRECT_URIS`, `SPLITFLOW_JWT_SIGNING_SECRET` (>= 32 bytes), and `SPLITFLOW_REPO_ROOTS`.

Verify local security invariants and toolchains before starting:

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

1. Run `splitflowd doctor --env-file ~/.splitflow/.env` (online) to verify `https://<your-host>/.well-known/oauth-protected-resource` returns `200 OK`.
2. In your MCP client, register `https://<your-host>/mcp` with OAuth 2.1 (PKCE S256).
3. Approve the consent screen and sign in with your allowlisted GitHub account.
