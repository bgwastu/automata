# Automata

A small self-hosted PaaS managed from a GitHub repo. Push a change and Automata deploys it on your server.

![Automata Apps dashboard with demo deployments, container status, and routes](ui/dashboard-demo.png)

- Run Docker images, Compose apps, or projects with a Dockerfile. Keep the source in your infra repo or point to another GitHub repo.
- Publish apps through Cloudflare Tunnel and back up Docker volumes to Cloudflare R2.
- See deploy status and per-container logs. Automata updates `:latest` images and rolls back failed deploys.

## Install

On a Linux server with Docker and the Compose plugin:

```sh
curl -fsSL https://raw.githubusercontent.com/bgwastu/automata/main/install.sh | sudo sh
sudoedit /etc/automata/env
```

Set `INFRA_REPO` to `owner/repo` and choose an `AUTOMATA_PASSWORD` for encrypting secrets. Set `GITHUB_TOKEN` if Automata needs to read private repos.

## Add an app

Put the server settings in `automata.yml` at the root of your infra repo:

```yaml
dashboard:
  domain: deploy.example.com
  auth: access              # access | password | open
encrypted_env:
  CLOUDFLARE_API_TOKEN: <encrypted token>
```

Run `sudo automata encrypt` on the server and pass the secret on stdin. Use its output as the value under `encrypted_env`.

`dashboard.auth` picks how the dashboard is locked, and a lock that cannot be checked keeps it shut:

- `access` (the default): add a Cloudflare Access application for `dashboard.domain`. Automata finds it and checks its token on every request.
- `password`: add an encrypted `DASHBOARD_PASSWORD` to the root `encrypted_env`.
- `open`: no lock. Only for a dashboard nobody else can reach.

The Cloudflare token needs **Cloudflare Tunnel Edit**, **Zone Read**, **DNS Edit**, **Access: Apps and Policies Read**, and **Access: Organizations, Identity Providers, and Groups Read**. Add **Workers R2 Storage Edit** if you use backups.

Each folder under `apps/` is an app. Add a `compose.yaml` or `Dockerfile`, or run an existing image with just `apps/whoami/automata.yml`:

```yaml
image: traefik/whoami:latest
port: 80
domains:
  - whoami.example.com
```

Automata points each domain at the tunnel and keeps its DNS record. A domain goes to the main service (the first in the compose file, or `service`) on `port`, which defaults to 3000. Use the long form for another service or port:

```yaml
domains:
  - { host: api.example.com, service: api, port: 8080 }
```

Run `automata check` in a checkout of the infra repo to see what Automata will make of it.

### Backups

Set the bucket once in the root config. Every app with `backup` on uses it:

```yaml
backup:
  bucket: my-backups
  prefix: server-1          # optional folder in the bucket
  schedule: "0 3 * * *"
  keep: { daily: 7, weekly: 4, monthly: 6 }
```

Then turn backups on per app. `backup: true` pauses the app's containers while its volumes are copied, so SQLite and similar files are captured at one instant. For a database that should keep serving, dump it into its volume first:

```yaml
backup:
  service: postgres
  before: pg_dump -U app app > /var/lib/postgresql/data/backup.sql
```

`mode: live` copies without pausing or a hook. Restoring from the dashboard first saves the app's current data as a new backup, and only replaces a volume once the snapshot has been fully downloaded and unpacked.

### Deployment history

Open an app's **Deployments** tab for source commits, image IDs, deployment results, and recent logs. Automata keeps the five most recent distinct releases it can restore, including the running release. Rollback reuses their saved Compose files and local images. App volumes keep their current data.

After a rollback, choose **Resume automatic deploys** to follow Git and image updates again. Run a backup before rolling back an app if its newer version changed the data format.

### Housekeeping

Every Sunday at 04:00 Automata deletes images and build cache unused for three days, preserves images retained for rollback, and pulls a newer cloudflared. Change it with `cleanup: "<cron>"` or turn it off with `cleanup: false`.

Automata updates itself to the latest release, and only installs releases signed with the project's release key. Set `self_update: false` to stop that.

Push the repo, then start Automata:

```sh
sudo systemctl start automata
```
