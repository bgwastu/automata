# Set up Automata

Use a Linux server with systemd, Docker, and Docker Compose. Start with one app and a dashboard you reach over SSH.

## Install and start

Check Docker, then install Automata:

```sh
sudo docker info
sudo docker compose version
curl -fsSLo automata-install.sh https://raw.githubusercontent.com/bgwastu/automata/main/install.sh
sudo sh automata-install.sh
```

The installer restarts an existing Automata service.

Create a directory for the infra config with these two files:

```yaml
# automata.yml
dashboard:
  auth: password
```

```yaml
# apps/whoami/automata.yml
image: traefik/whoami:latest
port: 80
```

In `/etc/automata/env`, set `INFRA_REPO` to the absolute path of the infra directory and set `DASHBOARD_PASSWORD`. Keep the file readable only by root.

From the infra directory, check the config with the service environment and start Automata:

```sh
sudo systemd-run --wait --pipe --collect \
  --property=EnvironmentFile=/etc/automata/env \
  /usr/local/bin/automata check "$PWD" --require-secrets &&
sudo systemctl start automata
```

On your workstation, forward the dashboard port:

```sh
ssh -N -L 127.0.0.1:8080:127.0.0.1:8080 user@server
```

Open [the dashboard](http://127.0.0.1:8080) and verify that **whoami** is running. Use `sudo journalctl -u automata -n 50` for startup errors and the app’s **Activity** tab for deploy errors.

## Deploy from GitHub

Commit the config to GitHub and set `INFRA_REPO=owner/repo` in `/etc/automata/env`. Append `#branch` to watch a different branch. Set `GITHUB_TOKEN` if Automata needs to read private repos. Restart Automata after editing the environment file. Future pushes sync automatically.

Use a Compose file, Dockerfile, or an `image` entry in each app directory.

Use `:latest` to follow a registry image automatically. Deploy history records the source commit and registry image references when available. Use a recorded digest in Git when you want to pin an earlier registry image.

## Schedule app jobs

Define recurring jobs in the app’s `automata.yml`:

```yaml
jobs:
  - name: refresh-cache
    service: app
    schedule: "0 * * * *"
    command: ["node", "scripts/refresh-cache.js"]
    timeout_seconds: 300
```

Use names that are unique within the app. Set `paused: true` to suspend the schedule. Automata runs jobs in the selected service’s image and records run history in SQLite.

## Publish with Cloudflare

Set `CLOUDFLARE_API_TOKEN` in `/etc/automata/env` or encrypt it in the root config. For routing, grant **Cloudflare Tunnel Edit**, **Zone Read**, and **DNS Edit**. For Access checks, grant **Access Apps and Policies Read** and **Access Organizations, Identity Providers, and Groups Read**.

Add `domains: [whoami.example.com]` to the app config. A route uses the main service by default. Set a different target with `{ host: api.example.com, service: api, port: 8080 }`.

To publish Automata itself, set `dashboard.domain` in the root config. Create an Access application for that hostname before setting `dashboard.auth: access`. If you use password login, keep `dashboard.auth: password`.

### Protect app routes

Grant **Access Apps and Policies Write** for Automata-managed Access applications. Define reusable Allow policy IDs in the root config:

```yaml
access_policies:
  staff: "<Cloudflare policy UUID>"
```

Opt in on each hostname:

```yaml
domains:
  - host: app.example.com
    access:
      policy: staff
      protect: ["/"]
      public_paths: ["/api", "/api/*"]
```

Use `allow_emails: [owner@example.com]` in place of `policy` for a dedicated allowlist. `protect: ["/"]` covers the hostname. Use paths such as `/admin` to scope protection. List `/api` and `/api/*` to allow both the endpoint and its subpaths through Access.

Edit shared policy membership in Cloudflare. Automata applies the configured policies and paths during sync. It verifies protection before publishing and attempts to pause routes if it cannot repair lost protection. Review changes to public paths in Git.

To adopt a dedicated Cloudflare Access application, set its UUID as `application_id` under `access`. Its paths and policy must already match. Attach a shared policy to Automata’s own dashboard application in Cloudflare. When a managed hostname is removed, its Cloudflare Access application stays in place.

## Store secrets

Set `AUTOMATA_PASSWORD` on the server and where you encrypt secrets. Keep a private backup of the passphrase.

```sh
automata encrypt < /path/to/secret
```

Put the ciphertext under `encrypted_env` in the app config. The root config accepts `encrypted_env.CLOUDFLARE_API_TOKEN`. The command preserves the input exactly, including any trailing newline.

For host-local secrets, list variable names under `secret_env`. Store `NAME=value` entries in `/etc/automata/secrets/<app>.env`. Keep the directory at `0700` and files at `0600`.

## Back up apps

Grant **Workers R2 Storage Edit**, then set `backup: { bucket: my-backups }` in the root config and `backup: true` on each app to back up. The default mode pauses the app during the copy. Set `backup.schedule` in the root config to change the default 03:00 host-local schedule. Use `backup.before` with `backup.service` when an app needs a database dump first.

Use **Backups** to find snapshots and use the host API to test or restore one. Include `DATA_DIR/state.json` and `DATA_DIR/operations.sqlite` in host backups. Use SQLite’s backup command or stop Automata before copying the database.

## Operate apps

The dashboard shows deployments, job runs, and activity. Run manual operations from the server through the operator socket:

```sh
operator() {
  sudo curl -fsS --unix-socket /var/lib/automata/operator.sock "$@"
}

operator -X POST http://localhost/api/apps/whoami/restart
```

If `DATA_DIR` is customized, use the socket in that directory.

| Method and path | Operation |
| --- | --- |
| `POST /api/sync` | Sync now and retry failed deploys |
| `POST /api/apps/<app>/restart` | Restart the app |
| `POST /api/apps/<app>/backup` | Back up the app now |
| `POST /api/apps/<app>/test-restore?snapshot=<id>` | Check a snapshot in a disposable directory |
| `POST /api/apps/<app>/restore?snapshot=<id>` | Restore volumes from a snapshot |
| `POST /api/apps/<app>/rollback?deployment=<id>` | Roll back to a retained deployment |
| `POST /api/apps/<app>/resume` | Resume automatic deploys |
| `POST /api/apps/<app>/jobs/<id>/run` | Run a job |
| `POST /api/apps/<app>/job-runs/<id>/cancel` | Cancel a run |

List available IDs with `GET /api/apps/<app>/snapshots`, `/deployments`, or `/jobs`. The jobs response includes recent runs.

To migrate existing API jobs, export their definitions and add them to the app’s YAML. Jobs with matching names keep their IDs and run history. Legacy jobs keep their schedules until the app declares `jobs`. Once it does, jobs omitted from the list are retired. An empty list retires every job for that app.

```sh
operator http://localhost/api/apps/whoami/jobs | jq '{jobs: [.jobs[] | del(.id, .next_at)]}'
```

### Remove an app or hostname

Remove the app folder or hostname from the infra repo and push. Automata applies the change on the next sync. Removing an app stops its containers and preserves its Docker volumes.

## Updates and schemas

Automata installs signed updates automatically unless `self_update: false` is set. Run `automata check /path/to/infra` before pushing to validate Automata YAML, hostnames, and Access policy references. The command runs locally. Add `--require-secrets` in the service environment to check required secrets.

See the [root](../schemas/root.json) and [app](../schemas/app.json) schemas for configuration options.
