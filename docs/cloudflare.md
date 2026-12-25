# Cloudflare Tunnel + Access (optional public entry point)

Atrium's default entry point is tailnet-only: `mesh.example.com` is a plain DNS A
record pointing at an always-on node's Tailscale IP, so only devices on the
tailnet can reach the web UI, and the username/password login is protected by
the tailnet perimeter.

This document is the **low-maintenance public option** for later — mainly when
a mobile app needs to reach the mesh without the Tailscale app. It uses only
Cloudflare: **Cloudflare Tunnel** gives one public HTTPS name that
load-balances across every node's own web UI, and **Cloudflare Access**
(Zero Trust) does the internet-facing authentication for us, so there is no
public login surface of our own to maintain.

Nothing here is required for the tailnet-only setup; keep this as a recipe for
when it is needed.

## What it looks like

```
browser/app ──HTTPS──> mesh.example.com (Cloudflare edge)
                         │  TLS, DDoS/WAF, Access login (Google/OTP/…)
                         │
                  Cloudflare Tunnel
                    ├── cloudflared on node A ──> http://127.0.0.1:7361 (node A UI)
                    ├── cloudflared on node B ──> http://127.0.0.1:7361 (node B UI)
                    └── cloudflared on node C ──> http://127.0.0.1:7361 (node C UI)
```

- Every node runs the same stack (storage, rqlite voter, control plane,
  coordinator) and serves the web UI on its own port 7361.
- Every node runs `cloudflared` with the **same tunnel token**. Each connector
  dials **outbound** to Cloudflare; Cloudflare spreads requests across the
  connected connectors and stops using one that drops. That is the highly
  available load balancer — no public IPs, no inbound ports, no Fly.io, no
  Dockerfile.
- The tunnel's ingress target is `http://127.0.0.1:7361`, which each connector
  resolves to **its own node**. So each connector fronts its own node.
- Tailscale remains for what it is good at: node-to-node data transfers and
  rqlite Raft between nodes. It is not needed on phones or in browsers.

Prerequisites:

- `mesh.example.com` (or a subdomain such as `app.mesh.example.com`) is already managed
  in Cloudflare DNS.
- A Cloudflare Zero Trust organisation (free plan covers up to 50 users).
- A node with a stable, persistent rqlite data directory (the always-on node or
  any node with the full stack).

## 1. Before exposing anything: lock down the node protocol

The public hostname must not expose the unauthenticated node/coordinator
endpoints. Node registration requires a per-admin enrollment token plus a
per-node token (see `docs/mesh.md`), so either:

- expose **only** the UI/user API paths that a browser needs with a
  `cloudflared` local config file that routes `/api/nodes/*` and
  coordinator-only paths to `http_status:404`, or
- put the node/coordinator API behind a separate hostname that is **not**
  public (tailnet only), and keep the public hostname for the UI/API only.

Do not publish the tunnel while `/api/nodes/register`,
`/api/nodes/<id>/status`, `/api/nodes/<id>/desired` or coordinator
placement/repair routes are reachable from the internet.

## 2. Create the tunnel

In the Cloudflare dashboard:

1. **Zero Trust → Networks → Tunnels → Create a tunnel**.
2. Connector type: **cloudflared**. Name it e.g. `atrium`.
3. Copy the tunnel token (`eyJ…`). It is a secret; treat it like a password.
4. Add a **Public Hostname**:
   - Subdomain/domain: `mesh.example.com` (or `app.mesh.example.com`)
   - Service: `http://127.0.0.1:7361`
   Cloudflare creates the proxied CNAME to `<tunnel-id>.cfargotunnel.com`.

## 3. Run a connector on every node

Install `cloudflared` on each node and run it with the token:

```bash
# Debian/Ubuntu
curl -fsSL https://pkg.cloudflare.com/cloudflare-main.gpg \
  | sudo tee /usr/share/keyrings/cloudflare-main.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/cloudflare-main.gpg] https://pkg.cloudflare.com/cloudflared any main" \
  | sudo tee /etc/apt/sources.list.d/cloudflared.list
sudo apt-get update && sudo apt-get install -y cloudflared

# systemd service with the token (remotely-managed tunnel)
sudo cloudflared service install <TUNNEL_TOKEN>
sudo systemctl enable --now cloudflared
```

or as a user service:

```ini
# ~/.config/systemd/user/cloudflared.service
[Unit]
Description=Cloudflare Tunnel for Atrium
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/bin/cloudflared tunnel --no-autoupdate run --token %h/.config/atrium/cloudflare-token
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
```

Store the token in a `0600` file (`~/.config/atrium/cloudflare-token`); never
commit it. The same token goes on every node that should serve the UI.

Check:

```bash
cloudflared tunnel info atrium        # connectors connected
curl -I https://mesh.example.com/          # 302 to Access / login
```

## 4. Put Cloudflare Access in front

In **Zero Trust → Access → Applications → Add an application → Self-hosted**:

1. Application domain: `mesh.example.com` (or the subdomain).
2. Policy: **Allow**, include the users who should use Atrium (an email list
   with **One-time PIN**, or a Google/Microsoft identity provider).
3. Session duration: e.g. 24h.
4. Optional hardening: `Block` policy for everyone else, country rules, or
   Cloudflare's free WAF/managed rules and rate limiting on the hostname.
5. Under **Settings → Authentication**, configure one-time PIN or an IdP —
   that is the public login; Atrium's own username/password becomes a second,
   app-level factor behind it.

Access protects the whole hostname. For a mobile app or an API client that
cannot do the interactive login, either:

- create an **Access Service Token** and send `CF-Access-Client-Id` /
  `CF-Access-Client-Secret` headers, or
- use Atrium's own OIDC/provider token once the API has token auth (preferred;
  a service token is fine for a personal app).

Access protects only the public hostname. Anything on a tailnet-only name stays
protected by Tailscale ACLs.

## 5. Mobile app implications

- A phone with no Tailscale can open `https://mesh.example.com` and sign in through
  Access (OTP/Google) — that is the main reason to turn this on.
- The tunnel fronts the **web UI**; a future native app should use API tokens
  (OIDC / Access service token) on a dedicated `api.mesh.example.com` hostname or on
  `/api/...` routes, not the admin UI session.
- The browser key cookie (the unlocked data key) travels through Cloudflare's
  TLS termination. Cloudflare already proxies the decrypted file downloads, so
  this is not a new exposure class — but if "Cloudflare must never see the data
  key" is a requirement, keep the key server-side in rqlite while unlocked and
  use sticky routing instead.

## 6. What this costs in maintenance

- Configure once: one tunnel, one public hostname, one Access policy.
- Updates: `cloudflared` package updates (`cloudflared --version`),
  `atrium upgrade` on nodes as usual.
- No origin IP, no inbound ports, no certificate renewal, no load-balancer
  machine to patch. Cloudflare handles TLS, DDoS, WAF and the internet-facing
  login (Access). Atrium still owns application login; keep it strong and use
  OIDC if it is available.

## Rollback

Delete the public hostname / tunnel in the Cloudflare dashboard and stop
`cloudflared` on the nodes. `mesh.example.com` can go back to an A record pointing
at a node's Tailscale IP; the tailnet-only setup is unchanged.
