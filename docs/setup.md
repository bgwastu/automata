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
schema_version: 2
dashboard:
  auth: password
encrypted_env:
  DASHBOARD_PASSWORD: "<ciphertext from automata encrypt>"
```

```yaml
# apps/whoami/automata.yml
image: traefik/whoami:latest
```

Set `INFRA_REPO` and `AUTOMATA_PASSWORD` in the root-only `/etc/automata/env`. Use the passphrase to encrypt the dashboard password before saving the YAML.

From the infra directory, check the config with the service environment and start Automata:

```sh
sudo systemd-run --wait --pipe --collect \
  --property=EnvironmentFile=/etc/automata/env \
  /usr/local/bin/automata check "$PWD" --deploy &&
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

Encrypt `CLOUDFLARE_API_TOKEN` under `encrypted_env` in the root config. For routing, grant **Cloudflare Tunnel Edit**, **Zone Read**, and **DNS Edit**. For Access checks, grant **Access Apps and Policies Read** and **Access Organizations, Identity Providers, and Groups Read**.

Add `routes: [{host: whoami.example.com, service: app, port: 80}]` to the app config. Each route names its Compose service. Image-only and Dockerfile-only apps use the generated service `app`.

To publish Automata itself, set `dashboard.domain` in the root config. Create an Access application for that hostname before setting `dashboard.auth: access`. If you use password login, keep `dashboard.auth: password`.

### Protect app routes

Grant **Access Apps and Policies Write** for Automata-managed Access applications. Define reusable Allow policy IDs in the root config:

```yaml
access_policies:
  staff: "<Cloudflare policy UUID>"
```

Opt in on each hostname:

```yaml
routes:
  - host: app.example.com
    service: web
    port: 3000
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

Put the ciphertext under `encrypted_env` in the app config. The root config also
accepts encrypted `DASHBOARD_PASSWORD` and `CLOUDFLARE_API_TOKEN`. The command
preserves the input exactly, including a trailing newline. Use `env` for plain
application settings shared through Compose interpolation.

```yaml
# apps/example/automata.yml
env:
  LOG_LEVEL: info
encrypted_env:
  API_TOKEN: "<ciphertext from automata encrypt>"
```

Set container environment variables in Compose using references to the app
config. Generated single-service apps receive the app variables automatically.
For an app with a remote `source`, an infra-side `compose.override.yaml` can wire
the published Compose services without modifying the source repository.

```yaml
# apps/example/compose.yaml
services:
  api:
    image: ghcr.io/example/api:latest
    environment:
      LOG_LEVEL: ${LOG_LEVEL}
      API_TOKEN: ${API_TOKEN:?required}
```

### Upgrade a schema 1 repository

1. Install the new Automata release. Repositories without `schema_version` keep
   their legacy config behavior during this step.
2. On a separate config revision, convert all app hostnames to `routes`.
   Replace implicit Compose variable injection with explicit service mappings.
   Convert `backup: true` to `backup: {}` and convert old backup commands to
   `backup: {mode: hook, hook: {service: db, command: ...}}`. Adopt existing scheduled
   jobs in app YAML before migrating. An omitted `jobs` list now removes the app's jobs.
3. Encrypt values declared through `secret_env` and remove that field. Set
   `schema_version: 2` in the root config. Run `automata check --deploy` using
   the service environment before pushing.
4. Verify the new app deployments and a rollback. Some retained schema 1
   deployments still need their original Compose files and host-local inputs.
   Retire those files after the corresponding deployments expire.

## Back up apps

Grant **Workers R2 Storage Edit**, then set `backup: { bucket: my-backups }` in the root config and `backup: {}` on each app to back up. The default mode pauses the app during the copy. Set `backup.schedule` in the root config to change the default 03:00 host-local schedule. Use `backup.mode: hook` with `backup.hook.service` and `backup.hook.command` when an app needs a database dump first.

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

Every accepted action returns an `operation_id` and a `Location` header. On the
operator socket, read `GET /api/operations/<id>` for status and
`GET /api/operations/<id>/logs` for output. App task and job history remain
available. List snapshot, deployment, and job IDs using
`GET /api/apps/<app>/snapshots`, `/deployments`, or `/jobs`.

To migrate existing API jobs, export their definitions and add them to the app’s YAML. Jobs with matching names keep their IDs and run history. With schema 2, both an omitted list and an empty list retire the app’s jobs.

```sh
operator http://localhost/api/apps/whoami/jobs | jq '{jobs: [.jobs[] | del(.id, .next_at)]}'
```

### Remove an app or hostname

Remove the app folder or hostname from the infra repo and push. Automata applies the change on the next sync. Removing an app stops its containers and preserves its Docker volumes.

## Updates and schemas

Automata installs signed updates automatically unless `self_update: false` is set. Run `automata check /path/to/infra` before pushing to validate Automata YAML, hostnames, and Access policy references. The command runs locally. Use `--deploy` in the service environment to also decrypt configuration and validate Compose, service targets, and job and backup hooks.

See the [root](../schemas/root.json) and [app](../schemas/app.json) schemas for configuration options.
