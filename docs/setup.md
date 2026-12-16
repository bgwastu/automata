# Set up Automata

Use a Linux server with systemd, Docker, the Docker Compose plugin, and OpenSSL 3. Start with one app and a dashboard you reach over SSH.

## Install and start

Check Docker, then install Automata. The installer verifies the release signature, and restarts an existing Automata service.

```sh
sudo docker info
sudo docker compose version
curl -fsSLo automata-install.sh https://raw.githubusercontent.com/bgwastu/automata/main/install.sh
sudo sh automata-install.sh
```

Edit the root-only `/etc/automata/env`:

- `AUTOMATA_PASSWORD` encrypts your secrets. Use a long random one, such as the output of `openssl rand -base64 24`, and keep a private copy.
- `INFRA_REPO=/root/infra` starts from a local folder.

Create that folder with a password-protected dashboard and one app. Save the dashboard password it prints.

```sh
with_env() { sudo systemd-run --wait --pipe --collect --property=EnvironmentFile=/etc/automata/env "$@"; }

with_env /usr/local/bin/automata init /root/infra
with_env /usr/local/bin/automata check /root/infra --deploy && sudo systemctl start automata
```

On your workstation, forward the dashboard port:

```sh
ssh -N -L 127.0.0.1:8080:127.0.0.1:8080 user@server
```

Open [the dashboard](http://127.0.0.1:8080) and verify that **whoami** is running. `sudo automata status` shows the same on the server, and `sudo journalctl -u automata -n 50` shows startup errors.

## Deploy from GitHub

Commit the folder to a GitHub repo, set `INFRA_REPO=owner/repo` in `/etc/automata/env`, and restart Automata. Append `#branch` to watch a branch other than `main`. Set `GITHUB_TOKEN` if Automata needs to read private repos. Pushes then sync on their own.

The repo has a root `automata.yml` for the server and one folder per app under `apps/`:

```yaml
# automata.yml
dashboard: automata.example.com
backup: my-backups
access_policies:
  me: "<Cloudflare policy UUID>"
env:
  CLOUDFLARE_API_TOKEN: <ciphertext>
```

An app folder holds a Compose file, a Dockerfile, or an `automata.yml` that names an `image` or another repo:

```yaml
# apps/api/automata.yml: build and run another repo's Compose file or Dockerfile
source: owner/api            # or owner/api#branch
routes:
  api.example.com: web:8080  # service:port
env:
  LOG_LEVEL: info
  API_TOKEN: <ciphertext>
backup: true
```

```yaml
# apps/whoami/automata.yml: run a published image
image: traefik/whoami:latest
routes:
  whoami.example.com: 80     # the port is enough with one service
```

`source` also accepts `{github, branch, commit, path}` to pin a commit or use a folder of the repo.

Use `:latest` to follow a registry image automatically. Deploy history records the source commit and registry image references when available. Use a recorded digest in Git when you want to pin an earlier registry image.

A deploy downloads and builds everything before it changes running containers. If that step fails, the app keeps running and Automata retries a few times. If the new containers do not stay up, Automata restores the previous release and waits for a new commit or `sudo automata sync`.

## Check every push

Add this workflow to the infra repo, and GitHub marks mistakes on the line that has them before the server sees them. `automata init` writes it for you.

```yaml
# .github/workflows/check.yml
name: check
on: [push, pull_request]
jobs:
  automata:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: bgwastu/automata@main
```

It validates every file, then resolves each app's Compose project as a deploy would, so a route to a service that does not exist or a variable that is never set fails here. Encrypted values are filled with placeholders. Two optional inputs check more: `password: ${{ secrets.AUTOMATA_PASSWORD }}` verifies that secrets decrypt, and `token` reads private `source` repos.

The same check runs on the server, on a folder or straight from GitHub: `automata check owner/infra`. Add `--deploy` in the service environment to verify with the real secrets.

For completion and hover help in your editor, start each file with its schema. In VS Code this needs the YAML extension.

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/bgwastu/automata/main/schemas/root.json
# yaml-language-server: $schema=https://raw.githubusercontent.com/bgwastu/automata/main/schemas/app.json
```

## Get alerts

Add a webhook to the root config. Slack and Discord webhook URLs work, as does anything that accepts a JSON POST.

```yaml
env:
  NOTIFY_WEBHOOK_URL: "<ciphertext from automata encrypt>"
```

Send a test with `sudo automata notify-test`. Automata sends a message when a deploy, backup or image update fails, an app stays unhealthy, a config is invalid, the infra repo cannot sync, or the disk is 90% full, and another when the problem is gone. A problem must last about a minute before it is sent.

## Schedule app jobs

Define recurring jobs in the app's `automata.yml`:

```yaml
jobs:
  - name: refresh-cache
    service: app
    schedule: "0 * * * *"
    command: ["node", "scripts/refresh-cache.js"]
    timeout_seconds: 300
```

Use names that are unique within the app. Set `paused: true` to suspend the schedule. Automata runs jobs in the selected service's deployed image and records run history. Changing jobs or backup settings does not redeploy the app.

## Publish with Cloudflare

Encrypt `CLOUDFLARE_API_TOKEN` under `env` in the root config. For routing, grant **Cloudflare Tunnel Edit**, **Zone Read**, and **DNS Edit**. For Access checks, grant **Access Apps and Policies Read** and **Access Organizations, Identity Providers, and Groups Read**.

Each route maps a hostname to `service:port`, or to a port alone when the app has one service. Wildcard hostnames need quotes: `"*.example.com": web:80`.

To publish Automata itself, set `dashboard` to its hostname, after creating a Cloudflare Access application for that hostname. To use password login there instead, write `dashboard: {domain: automata.example.com, auth: password}`.

### Protect app routes

Grant **Access Apps and Policies Write** for Automata-managed Access applications. Create reusable Allow policies in Cloudflare and name their IDs under `access_policies` in the root config. A policy name protects the whole hostname:

```yaml
routes:
  admin.example.com: {to: web:3000, access: me}
```

The mapping form scopes it:

```yaml
routes:
  app.example.com:
    to: web:3000
    access:
      policy: me
      protect: [/admin]          # default: / , the whole hostname
      public: [/admin/api/**]    # /admin/api and everything under it
```

Edit policy membership in Cloudflare. Automata applies the configured policies and paths during sync. It verifies protection before publishing and attempts to pause routes if it cannot repair lost protection. Review changes to public paths in Git.

To adopt a dedicated Cloudflare Access application, set its UUID as `application_id` under `access`. Its paths and policy must already match. Keeping the ID lets a rebuilt server take the application over again. Attach a shared policy to Automata's own dashboard application in Cloudflare. When a managed hostname is removed, its Cloudflare Access application stays in place.

## Store secrets

Encrypt on the server, which has the passphrase. Type the value, then press Ctrl-D twice; or pipe a file in.

```sh
sudo systemd-run --pipe --wait --collect --property=EnvironmentFile=/etc/automata/env /usr/local/bin/automata encrypt
```

Put the ciphertext in `env`, next to plain settings. Automata recognizes it and decrypts it on the server. The root `env` accepts `DASHBOARD_PASSWORD`, `CLOUDFLARE_API_TOKEN`, and `NOTIFY_WEBHOOK_URL`. The command preserves the input exactly, including a trailing newline.

Compose files reference the app's variables. Image-only and Dockerfile-only apps receive them automatically. For an app with a remote `source`, an infra-side `compose.override.yaml` can wire the published Compose services without modifying the source repository.

```yaml
# apps/example/compose.yaml
services:
  api:
    image: ghcr.io/example/api:latest
    environment:
      LOG_LEVEL: ${LOG_LEVEL}
      API_TOKEN: ${API_TOKEN:?required}
```

With a passphrase of 20 characters or more, each value needs 32 MB of memory to decrypt. A shorter one costs 512 MB per value, to slow down guessing. Values written by earlier versions keep the higher cost until you run `automata reencrypt /path/to/infra` with the passphrase set.

## Back up apps

Grant **Workers R2 Storage Edit**, then set `backup: my-backups` in the root config and `backup: true` on each app to back up. The app is paused during the copy, for as long as the copy takes. An app that needs a database dump first names the command instead:

```yaml
backup:
  hook: {service: db, command: pg_dump -U app app > /var/lib/postgresql/data/backup.sql}
```

The root `backup` also takes `{bucket, prefix, schedule, keep}`, and an app `{schedule, mode: live}`. The default schedule is 03:00 server-local.

A backup holds the app's Compose volumes. It does not hold writable bind mounts, external volumes, or unnamed volumes; Automata warns about each one it finds. R2 deletes snapshots by age whether or not newer ones arrive, so set up alerts, and check a restore now and then.

```sh
sudo automata snapshots <app>
sudo automata test-restore <app> <snapshot>
sudo automata restore <app> <snapshot>
```

To move to a new server, install Automata with the same `AUTOMATA_PASSWORD` and `INFRA_REPO`, let the apps deploy, then restore each one.

## Operate apps

On the server, `automata help` lists the commands. They need `sudo` and a running service.

```sh
sudo automata status                        # apps and anything that needs attention
sudo automata sync                          # pull now and retry failed deploys
sudo automata logs <app>
sudo automata restart <app>
sudo automata deployments <app>             # lists ids for rollback
sudo automata rollback <app> <deployment>   # holds automatic deploys
sudo automata resume <app>
sudo automata backup <app>
sudo automata jobs <app>
sudo automata run <app> <job>
```

If `DATA_DIR` is customized, pass the same value: `sudo DATA_DIR=/path automata status`.

### Remove an app or hostname

Remove the app folder or hostname from the infra repo and push. Automata applies the change on the next sync. Removing an app stops its containers and preserves its Docker volumes.

## Updates, cleanup, and server state

Automata installs signed updates automatically unless `self_update: false` is set. A new version that cannot stay up through three starts is replaced by the previous one and not installed again.

A weekly job removes dangling images, build cache older than three days, and the images of releases that are no longer retained. It leaves other tagged images alone. Set `cleanup: false` to turn it off, or a cron expression to change when it runs.

Server state is in `/var/lib/automata`: `state.json`, `operations.sqlite` with deployment, job and activity history, and `monitoring.sqlite`. To copy a database, use SQLite's backup command or stop Automata first.

## Upgrade from 0.16

Installing over 0.16 moves deployment history into `operations.sqlite` and keeps the old file as `state.json.pre-0.17`. Coming straight from 0.16 to 0.18 or later, each app is deployed once more.

Check these before you upgrade:

- Schema 1 is gone, and a missing root `automata.yml` is now an error.
- `access.allow_emails` is gone. Create a reusable policy in Cloudflare and use `access.policy`.
- Scripts that call the operator socket keep working. The commands above replace them.

The longer forms from 0.17 and earlier, such as a list of routes or `encrypted_env`, still work.
