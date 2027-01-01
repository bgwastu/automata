# Cloudflare

Create an API token, encrypt it, and set it as `CLOUDFLARE_API_TOKEN` in the root `env`. It needs:

| For | Permission |
|---|---|
| Routes | Cloudflare Tunnel Edit, Zone Read, DNS Edit |
| Checking sign-in | Access Apps and Policies Read, Access Organizations, Identity Providers, and Groups Read |
| Managing sign-in on app routes | Access Apps and Policies Write |
| Backups | Workers R2 Storage Edit |

## Routes

A route maps a hostname to `service:port`, or to a port alone when the app has one service. Quote wildcards: `"*.example.com": web:80`.

Automata creates the tunnel, runs `cloudflared`, and keeps a DNS record for each hostname. It refuses to replace a DNS record it did not create. Every ten minutes it compares the tunnel and its DNS records with the repo, and puts back what someone changed in Cloudflare.

## Publish the dashboard

Create a Cloudflare Access application for the hostname, then set `dashboard` to it. Automata checks the Access token on every request, and shows nothing when no application covers the hostname.

To use a password there, write `dashboard: {domain: automata.example.com, auth: password}`.

## Protect app routes

Create a reusable Allow policy in Cloudflare and name its ID under `access_policies` in the root file. The name then protects a whole hostname:

```yaml
routes:
  admin.example.com: {to: web:3000, access: me}
```

The longer form picks paths:

```yaml
routes:
  app.example.com:
    to: web:3000
    access:
      policy: me
      protect: [/admin]          # default: / , the whole hostname
      public: [/admin/api/**]    # /admin/api and everything under it
```

Edit who the policy allows in Cloudflare. Automata applies the policy and the paths, verifies them before it publishes the route, and pauses the route if protection is lost and cannot be repaired. A problem with one hostname holds only its own app.

To take over an Access application that already exists, set its UUID as `application_id` under `access`. Its paths and policy must match. Keep the ID in Git, so a rebuilt server can take the application over again.

### Stop managing a hostname

Write `access: false`. Automata lets go of the Access application, which stays in Cloudflare and keeps protecting the hostname. Delete it there to make the hostname public.

Deleting the `access` lines alone is an error that holds the app, so a slip in Git cannot expose it. Removing the whole route or app deletes the Access application Automata created once its route and DNS record are gone; applications adopted via `application_id` or modified in Cloudflare are kept.
