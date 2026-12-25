# Highly available edge routers with Cloudflare Tunnel + Tailscale

Status: **implemented edge resolver + design note**. The read-only resolver
service and admin toggle are implemented. The broader client-side latency
selection and Cloudflare deployment recipe are still being progressed.

## The idea in one picture

```
                         mesh.example.com
                              │
                    Cloudflare DNS + Tunnel
                 (Cloudflare spreads connections
                    across every connected router)
                 ┌────────────┴────────────┐
                 │                         │
        cloudflared on router A   cloudflared on router B
        (Fly.io VM, VPS, home     (another VM/machine,
         server, …)               own failure domain)
                 │                         │
                 └────────────┬────────────┘
                              │  same public, read-only resolver
                              ▼
                 ┌─────────────────────────┐
                 │  healthy mesh node      │
                 │  Tailscale IP : 7361    │
                 └────────────┬────────────┘
                              │
                 clients already on the tailnet connect
                 directly to that node over Tailscale
```

The public hostname is only a **front door and discovery service**. The
router does not need to proxy family data or hold an authenticated user
session. It answers with the Tailscale address of a healthy node; the client
then talks to that node on the tailnet.

## Why this is appealing

- **No single-server dependency for public DNS/routing.** Today the edge is
  effectively one machine. Two or more routers in separate failure domains
  (two Fly.io VMs, a VPS plus a home server, etc.) can each run a
  `cloudflared` connector for the same tunnel.
- **Cloudflare Tunnel is already the load balancer.** Connectors dial
  outbound to Cloudflare; Cloudflare keeps healthy connectors in rotation and
  drops a failed one automatically. No public IPs, no inbound firewall ports,
  no separate load-balancer machine.
- **Tailscale stays the private data path.** Node-to-node storage traffic and
  rqlite Raft continue over Tailscale. The public side never gets storage or
  coordinator credentials.
- **No public authentication on the router.** The resolver only returns the
  active Tailscale IP list. Tailscale itself is still the access boundary: a
  `100.64.0.0/10` address is not reachable by an arbitrary internet client, so
  handing it out does not grant access. Users/clients must be on the tailnet
  (or their preferred VPN route to it).
- **Public response contains no PII.** The response is a JSON array of
  addresses only: `["100.64.0.11", "100.64.0.10"]`. No usernames, node
  names/owners, versions, file paths, logs or volume details are returned.
- **Version priority.** Active nodes are ordered newest Atrium version first
  (numeric version order), then by most recent heartbeat and address. A client
  should prefer entries in order so it does not hit an old web server while a
  roll-out is in progress.

## Pieces

1. **Router fleet (2+ full nodes)**
   - Each resolver/Edge node is still a normal full Atrium node: rqlite voter,
     control plane, coordinator, storage volumes and all. It just also runs the
     extra read-only resolver service when an administrator enables **Edge**
     for that node in the portal (Mesh page).
   - Edge is a separate listener/router on port `8081` by default
     (`edge_enabled` / `edge_bind` in node desired config). It is independent
     of the control-plane port `7361`; it does not proxy requests and never
     calls back into the local control plane.
   - No dedicated VMs are required if the mesh already has two reliable
     always-on nodes. Each runs `cloudflared` with the shared tunnel token,
     pointing at the local resolver (`http://127.0.0.1:8081`), not at port
     `7361`.
   - The resolver routes are only `GET /` and `GET /resolve`; everything else
     is `404`. No control-plane, coordinator, auth or user API is served from
     this listener.

2. **Cloudflare DNS + Tunnel**
   - `mesh.example.com` is proxied through Cloudflare to the tunnel.
   - Every router runs a connector for the same tunnel; Cloudflare balances
     requests across connected connectors.
   - A router that dies loses its connector and is removed from rotation.
   - Optional later: Cloudflare Access or WAF on a separate UI hostname; the
     resolver endpoint itself can stay unauthenticated because its output is
     only Tailscale addresses.

3. **Health and ordering source**
   - The resolver queries local rqlite `mesh_nodes` joined with `nodes` for
     active nodes (`healthy = 1`, recent heartbeat, non-empty `tailnet_ip`) and
     keeps a two-second cache so public bursts do not hammer rqlite.
   - Only valid Tailscale ranges are returned: IPv4 `100.64.0.0/10` or the
     Tailscale IPv6 ULA prefix `fd7a:115c:a1e0::/48`. LAN/public/garbage
     addresses are dropped.
   - Ordering is newest running Atrium version first, then most recent
     heartbeat, then address. This avoids sending a new client to an outdated
     web server during a roll-out.
   - Client-specific latency/geography is not calculated server-side yet:
     browser requests through Cloudflare expose the client IP and Cloudflare
     headers (`CF-Connecting-IP`, `CF-IPCountry`, `CF-Ray` colo), but not GPS,
     and we do not derive node coordinates from network addresses (owners may
     set an explicit, private map-position ZIP for the Map page's globe). For now
     the resolver returns all
     active addresses in priority order; clients/apps can probe the returned
     nodes over Tailscale and choose the lowest-latency one.

4. **Client handoff**
   - The response is JSON array of IPs only; clients append the standard
     control-plane port (`7361`) or use their configured port.
   - The resolver never proxies `/api/nodes/*`, coordinator routes, or user
     APIs. There is no loopback from the resolver back into the control plane.
   - A non-tailnet client cannot connect to the returned `100.x` address; that
     is expected. Supporting non-tailnet clients would require a separate
     tailnet reverse proxy or Cloudflare Access design.

## Open questions / next steps

- **Latency / closest node.** IP geolocation is approximate; browser requests
  only give an IP/Cloudflare colo unless the user grants location. The clean
  option is client-side latency probing over Tailscale, or optional node
  geographic tags in mesh metadata. This is not implemented yet.
- **Upgrade disconnect UX.** Upgrading the node hosting the current portal
  briefly drops its HTTP service. The SPA should show a reconnect overlay and
  retry health checks instead of surfacing fetch errors; if a separate
  always-on Edge/load-balancer front is available, it can route around the
  restarting node. Session and password-managed key cookies remain on the same
  origin.
- **Cloudflare tunnel recipe.** Point each connector at `127.0.0.1:8081` on
  its own resolver node; keep every other route off the public hostname.
- **Tests/rollout.** Unit tests cover Tailscale-range filtering and version
  ordering; add end-to-end router failover and resolver exposure checks when
  the Cloudflare tunnel setup is wired up.

## Implemented pieces

- [x] Read-only resolver router (`atrium-control/src/resolver.rs`) with only
      `GET /` and `GET /resolve`, 404 fallback, no proxy/control-plane access.
- [x] Node desired-config fields `edge_enabled` / `edge_bind` (default
      `0.0.0.0:8081`) and dynamic in-process resolver start/stop supervisor.
- [x] Admin-only `POST /api/nodes/:id/edge` toggle; Mesh page Edge button and
      `Edge running` / `Edge error` status pill.
- [x] Resolver returns only active Tailscale IPs ordered by newest version.
- [ ] Client-side lowest-latency selection and optional geo hints.
- [ ] Cloudflare Tunnel multi-connector deployment recipe and failover test.
- [ ] Upgrade reconnect overlay / switching portals around restarts.

## Relationship to existing docs

- [`cloudflare.md`](cloudflare.md) describes running `cloudflared` on every
  full node and optionally putting Cloudflare Access in front of the UI.
- [`mesh.md`](mesh.md) describes the current single-entrypoint, tailnet-only
  default (`mesh.example.com` A record pointing at one node's Tailscale IP) and the
  full-stack-per-node model.
- This note is an alternative/evolution: separate always-on router machines
  for HA public routing, returning tailnet node addresses rather than making
  every storage node a public web server.
