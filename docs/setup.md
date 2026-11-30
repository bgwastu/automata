# Set up Automata

Start with a password-protected dashboard and one sample app on your Linux server. You can add a GitHub repo, public domains, and backups afterward.

If Automata is already installed, check the existing service and configuration before running the installer. The installer restarts an existing service.

## 1. Install

Use a Linux server with systemd and a sudo-capable account. Check that Docker is running and the Compose plugin is installed:

```sh
sudo docker info
sudo docker compose version
```

Download and run the installer:

```sh
curl -fsSLo automata-install.sh https://raw.githubusercontent.com/bgwastu/automata/main/install.sh &&
sudo sh automata-install.sh
```

## 2. Configure your first app

On the server, make a fresh config directory:

```sh
mkdir -p "$HOME/automata-infra/apps/whoami"
cd "$HOME/automata-infra"
pwd
```

Create `automata.yml` in that directory:

```yaml
dashboard:
  auth: password
```

Create `apps/whoami/automata.yml`:

```yaml
image: traefik/whoami:latest
port: 80
```

Run `sudoedit /etc/automata/env`. Set `INFRA_REPO` to the absolute path printed by `pwd` and set `DASHBOARD_PASSWORD` to a strong password. Keep the file readable only by root.

## 3. Start and verify

From the config directory, validate it with the same environment systemd gives Automata:

```sh
sudo systemd-run --wait --pipe --collect \
  --property=EnvironmentFile=/etc/automata/env \
  /usr/local/bin/automata check "$PWD" --require-secrets &&
sudo systemctl start automata &&
sudo systemctl is-active automata
```

From your workstation, open an SSH tunnel. Replace `user@server` with your SSH login:

```sh
ssh -N -L 127.0.0.1:8080:127.0.0.1:8080 user@server
```

Open [the dashboard](http://127.0.0.1:8080), sign in, and wait for **whoami** to show **Running** after the first sync. If the service fails to start, check `sudo journalctl -u automata -n 50 --no-pager`. For a failed app deploy, open its **Activity** tab.

### Setting up with an AI agent

Confirm the target server and config location before making changes. On an existing installation, inspect the current config and service before running the installer or altering settings. Have the user enter credentials through a private input method or directly on the server. Ask before creating public routes or changing Cloudflare settings. Verify the config, service, and first app before reporting success. If the agent cannot access the host or dashboard, report which check still needs verification.

## Deploy from GitHub

Add the two YAML files to your GitHub repo. Set `INFRA_REPO=owner/repo` in `/etc/automata/env`, or use `owner/repo#branch` for a different branch. For a private repo, set `GITHUB_TOKEN` to a token with read access to that repo and any private app source repos. Restart Automata after changing the service environment. Automata picks up future pushes automatically.

For apps you build yourself, put a Compose file or Dockerfile in the app folder.

## Publish with Cloudflare

Create a Cloudflare token with **Cloudflare Tunnel Edit**, **Zone Read**, **DNS Edit**, **Access Apps and Policies Read**, and **Access Organizations, Identity Providers, and Groups Read**. Add **Workers R2 Storage Edit** for backups. Set `CLOUDFLARE_API_TOKEN` in the service environment or [encrypt it in the root config](#encrypt-secrets).

To publish the dashboard, add `dashboard.domain` to the root YAML. Keep `auth: password` for password login, or create a Cloudflare Access application for that hostname before switching to `auth: access`. Use `auth: open` only for an isolated dashboard.

To publish the sample app, add `domains: [whoami.example.com]` to its YAML. Routes use the main service by default. Specify another with `{ host: api.example.com, service: api, port: 8080 }`.

Check the dashboard’s **Status** page for sync progress and the app’s **Overview** for its published routes. Restart the service if you changed `/etc/automata/env` so it reads the new settings.

## Encrypt secrets

Set `AUTOMATA_PASSWORD` in the environment where you run `automata encrypt`. Use the same strong passphrase on the server and keep it separate from `DASHBOARD_PASSWORD`.

```sh
automata encrypt < /path/to/private-secret-file
```

The command reads the value exactly as supplied, including any trailing newline, and prints ciphertext. Put the result under `encrypted_env`. In the root file this field accepts `CLOUDFLARE_API_TOKEN`. In an app file it accepts the app's secret variables:

```yaml
encrypted_env:
  JWT_SECRET: "<ciphertext from automata encrypt>"
```

Commit the ciphertext and sync. Automata uses age passphrase encryption internally. The server can deploy unattended once configured. Keep a private backup of the passphrase so a replacement server can decrypt the repo.

For apps using host-local files, `secret_env` still selects variables from `/etc/automata/secrets/<app>.env`. Keep the directory at `0700` and files at `0600`. Each line is a literal `NAME=value`, with JSON double quotes available for multiline values.

### Manage Cloudflare Access policies

For hostnames Automata should manage, add Access settings to the app config:

```yaml
domains:
  - host: app.example.com
    access:
      allow_emails: [owner@example.com]
      protect: ["/"]
      public_paths: ["/api", "/api/*"]
```

`protect: ["/"]` covers the entire hostname. List sections such as `/admin` to scope protection. Specify both `/api` and `/api/*` for the endpoint and its subpaths. Routes without `access` can still use policies managed in Cloudflare.

Grant the account-scoped **Access Apps and Policies Write** permission to the existing `CLOUDFLARE_API_TOKEN`. The same token manages the tunnel, DNS, and Access. Policy creation, adoption, edits, and retirement require [approval on the server](#approve-an-infra-sync). Automata verifies the policy before publishing a newly protected route.

To adopt an existing application, set `application_id` to its Cloudflare ID. It must cover only this hostname and already match the proposed paths and inline email allowlist. Resolve overlapping applications in Cloudflare before adopting. Automata keeps its own dashboard’s Access application outside this feature.

Automata checks managed policies during sync and repairs drift against the last approved policy. **App → Overview → Routes** shows ownership, and **Status** and **Activity** show checks and repairs. If Automata detects lost protection and cannot repair it, it attempts to pause the affected route through the tunnel. Cloudflare API outages can delay verification, repairs, and route pauses. To pause policy writes while keeping reads and tunnel management, remove the Access write permission from the token.

Remove a managed route and approve the sync on the server to retire management. The Cloudflare Access application remains in place. Include `DATA_DIR/state.json` in host backups to preserve ownership records alongside the Git config.

## Back up and restore

Set `backup: { bucket: my-backups }` in the root file and `backup: true` in each app you want backed up. Automata pauses the app while copying its volumes. The default schedule is 03:00 in the host’s time zone. Customize it with `backup.schedule`, `backup.prefix`, and `backup.keep` in the root file. Apps that need a database dump can use a `backup.before` hook with `backup.service`.

The **Backups** tab shows snapshots and backup status. From the server, use `test-restore` to extract and check a disposable copy. Use `restore` to stage the backup, save an undo copy, and check app health after applying it. Automata attempts recovery from the undo copy if the restore fails or is interrupted. Both actions use the [host-only API](#operate-apps).

## Operate apps

The dashboard is read-only. Search the Apps list by app name or hostname.

- **Deployments** shows up to five retained releases and their logs.
- **Jobs** shows schedules, run history, and logs. Jobs run in one-off containers using a deployed service’s image and volumes.
- **Activity** shows recent deploys, backups, restores, and job runs. Expand **Task output** to follow the live stream.
- **Host backups** should include `DATA_DIR/operations.sqlite` for job definitions and run history. Use SQLite’s backup command or copy the database while Automata is stopped.
- **Updates** use signed releases and are enabled by default. Set `self_update: false` to disable them. The weekly cleanup schedule is configurable through `cleanup`.

Run manual operations on the server over the Unix socket in `DATA_DIR`. The socket is accessible to the service user and root. If your scripts previously sent writes to the dashboard URL, point them at this socket. Run the following in your server shell, adjusting the socket path if you set a custom `DATA_DIR`:

```sh
operator() {
  sudo curl -fsS --unix-socket /var/lib/automata/operator.sock "$@"
}

operator -X POST http://localhost/api/apps/whoami/restart
```

| Method and path | Operation |
| --- | --- |
| `POST /api/sync` | Sync now and retry failed deploys |
| `POST /api/apps/<app>/restart` | Restart the app |
| `POST /api/apps/<app>/backup` | Back up the app now |
| `POST /api/apps/<app>/test-restore?snapshot=<id>` | Test a snapshot from `GET /api/apps/<app>/snapshots` |
| `POST /api/apps/<app>/restore?snapshot=<id>` | Restore the snapshot to the app |
| `POST /api/apps/<app>/rollback?deployment=<id>` | Roll back to an eligible release from `GET /api/apps/<app>/deployments` |
| `POST /api/apps/<app>/resume` | Resume automatic deploys after a rollback |
| `POST /api/apps/<app>/jobs` | Create a scheduled job |
| `PATCH /api/apps/<app>/jobs/<id>` | Replace a job’s settings |
| `DELETE /api/apps/<app>/jobs/<id>` | Delete a scheduled job |
| `POST /api/apps/<app>/jobs/<id>/run` | Queue a run now |
| `POST /api/apps/<app>/job-runs/<id>/cancel` | Cancel a run |

Send `Content-Type: application/json` when creating or updating a job. The body includes `name`, `service`, `schedule` (cron), and `command` (an array of arguments). Get job and run IDs from `GET /api/apps/<app>/jobs`. Follow manual app tasks in the dashboard’s **Activity** tab.

### Approve an infra sync

When **Status** shows **Review required**, fetch the plan using the `operator` shell function above:

```sh
operator http://localhost/api/sync/preview
```

Review the listed app, route, and Access changes. If `access_blocked` is `true`, resolve the issues in the plan first. To approve the plan you reviewed, substitute its `id` in the following command:

```sh
operator -X POST 'http://localhost/api/sync?approved=PLAN_ID'
```

The sync runs in the background. Approval applies to the plan with that ID. If it changes before the sync runs, fetch and review the new plan. Check the dashboard’s **Status** page for the result.

## Configuration reference

Generate editor schemas with `automata schema root` and `automata schema app`, or use the checked-in [root](../schemas/root.json) and [app](../schemas/app.json) schemas. `automata check` also validates rules across files, such as duplicate hostnames. Run `automata check /path/to/infra --require-secrets` in the service environment to verify the credentials and app secret files.
