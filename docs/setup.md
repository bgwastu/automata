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

The repo has a root `automata.yml` with `schema_version: 2` and one folder per app under `apps/`. Each app folder holds a Compose file, a Dockerfile, or an `image` entry in its `automata.yml`. An app can instead point at another repo:

```yaml
# apps/example/automata.yml
source:
  github: owner/app
  branch: main
```

Use `:latest` to follow a registry image automatically. Deploy history records the source commit and registry image references when available. Use a recorded digest in Git when you want to pin an earlier registry image.

A deploy downloads and builds everything before it changes running containers. If that step fails, the app keeps running and Automata retries a few times. If the new containers do not stay up, Automata restores the previous release and waits for a new commit or `sudo automata sync`.

### Check before you push

Releases include `automata-aarch64-macos` and `automata-x86_64-macos` for your workstation, next to the Linux builds:

```sh
curl -fsSLo automata https://github.com/bgwastu/automata/releases/latest/download/automata-aarch64-macos
chmod +x automata
./automata check /path/to/infra
```

`check` validates configuration, hostnames, and Access policy references. Add `--deploy` in the service environment on the server to also decrypt secrets and validate Compose, service targets, and hooks. See the [root](../schemas/root.json) and [app](../schemas/app.json) schemas for every option.

## Get alerts

Add a webhook to the root config. Slack and Discord webhook URLs work, as does anything that accepts a JSON POST.

```yaml
encrypted_env:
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

Encrypt `CLOUDFLARE_API_TOKEN` under `encrypted_env` in the root config. For routing, grant **Cloudflare Tunnel Edit**, **Zone Read**, and **DNS Edit**. For Access checks, grant **Access Apps and Policies Read** and **Access Organizations, Identity Providers, and Groups Read**.

Add routes to the app config. Each route names its Compose service. Image-only and Dockerfile-only apps use the generated service `app`.

```yaml
routes:
  - {host: whoami.example.com, service: app, port: 80}
```

To publish Automata itself, set `dashboard.domain` in the root config. Create an Access application for that hostname before setting `dashboard.auth: access`. If you use password login, keep `dashboard.auth: password`.

### Protect app routes

Grant **Access Apps and Policies Write** for Automata-managed Access applications. Create reusable Allow policies in Cloudflare and name their IDs in the root config:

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

`protect: ["/"]` covers the hostname. Use paths such as `/admin` to scope protection. List `/api` and `/api/*` to allow both the endpoint and its subpaths through Access.

Edit policy membership in Cloudflare. Automata applies the configured policies and paths during sync. It verifies protection before publishing and attempts to pause routes if it cannot repair lost protection. Review changes to public paths in Git.

To adopt a dedicated Cloudflare Access application, set its UUID as `application_id` under `access`. Its paths and policy must already match. Keeping the ID lets a rebuilt server take the application over again. Attach a shared policy to Automata's own dashboard application in Cloudflare. When a managed hostname is removed, its Cloudflare Access application stays in place.

## Store secrets

```sh
automata encrypt < /path/to/secret
```

Put the ciphertext under `encrypted_env` in the app config. The root config accepts `DASHBOARD_PASSWORD`, `CLOUDFLARE_API_TOKEN`, and `NOTIFY_WEBHOOK_URL`. The command preserves the input exactly, including a trailing newline. Use `env` for plain application settings.

```yaml
# apps/example/automata.yml
env:
  LOG_LEVEL: info
encrypted_env:
  API_TOKEN: "<ciphertext from automata encrypt>"
```

Set container environment variables in Compose using references to the app config. Image-only and Dockerfile-only apps receive the app variables automatically. For an app with a remote `source`, an infra-side `compose.override.yaml` can wire the published Compose services without modifying the source repository.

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

Grant **Workers R2 Storage Edit**, then set `backup: { bucket: my-backups }` in the root config and `backup: {}` on each app to back up. The default mode pauses the app during the copy, for as long as the copy takes. Set `backup.schedule` to change the default 03:00 server-local schedule. Use `backup.mode: hook` with `backup.hook.service` and `backup.hook.command` when an app needs a database dump first.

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

0.17 installs over 0.16 without redeploying apps. It moves deployment history into `operations.sqlite` and keeps the old file as `state.json.pre-0.17`.

Check these before you upgrade:

- The root `automata.yml` needs `schema_version: 2`. Schema 1 is gone, and a missing root file is now an error.
- `access.allow_emails` is gone. Create a reusable policy in Cloudflare and use `access.policy`.
- A backup hook needs `backup.mode: hook`.
- Scripts that call the operator socket keep working. The commands above replace them.
