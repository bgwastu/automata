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

To adopt a dedicated Cloudflare Access application, set its UUID as `application_id` under `access`. Its paths and policy must already match. Attach a shared policy to Automata’s own dashboard application in Cloudflare. Removing a managed route and approving the sync leaves its Cloudflare Access application in place.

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
| `POST /api/apps/<app>/jobs` | Create a job |
| `PATCH /api/apps/<app>/jobs/<id>` | Change a job |
| `DELETE /api/apps/<app>/jobs/<id>` | Delete a job |
| `POST /api/apps/<app>/jobs/<id>/run` | Run a job |
| `POST /api/apps/<app>/job-runs/<id>/cancel` | Cancel a run |

List available IDs with `GET /api/apps/<app>/snapshots`, `/deployments`, `/jobs`, or `/job-runs`. For a job create or update, send JSON with `name`, `service`, `schedule`, and `command`.

### Approve app and hostname removals

Removing a running app or an existing hostname requires approval. When **Status** shows **Review required**, fetch the preview on the server:

```sh
operator http://localhost/api/sync/preview
```

Review the app, route, and Access changes. Resolve any `access_blocked` issue before approving. Use the preview’s `id`:

```sh
operator -X POST 'http://localhost/api/sync?approved=PLAN_ID'
```

Check **Status** for the result. If the plan changed, fetch a new preview.

## Updates and schemas

Automata installs signed updates automatically unless `self_update: false` is set. Validate an infra directory with `automata check /path/to/infra`. Add `--require-secrets` in the service environment to check required secrets.

See the [root](../schemas/root.json) and [app](../schemas/app.json) schemas for configuration options.
