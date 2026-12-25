# Cloudflare Tunnel recipe (no VPS / no edge VM)

Cloudflare Tunnel can replace a VPS load balancer by running the **same
connector token** on multiple control-capable mesh nodes. Cloudflare
distributes traffic across connected `cloudflared` replicas and fails over
automatically when a node goes offline.

1. Create a tunnel in Cloudflare Zero Trust and add a public hostname
   (e.g. `mesh.example.com`) routed to `http://127.0.0.1:8080` (the `atrium edge` entrypoint; it fronts
   both the control plane and the coordinator).
2. On each control-capable node (alongside rqlite + `atrium control`):
   ```bash
   cloudflared tunnel run --token <TUNNEL_TOKEN>
   ```
   Use a service manager (`cloudflared service install <token>` or systemd)
   so it restarts at boot.
3. In the Atrium mesh config, set `network_mode`/`ingress` appropriately (for
   example `ingress.mode=cloudflare-tunnel`, `public=true`) and enable OIDC:
   public ingress requires `auth_provider=oidc`.
4. Keep rqlite at 3 voters across nodes so metadata remains available when one
   control node is offline.

If you prefer a locally-managed tunnel instead of the token flow, copy
`config.yml.example` to each connector's `/etc/cloudflared/config.yml` and run
`cloudflared tunnel --config /etc/cloudflared/config.yml run`.
