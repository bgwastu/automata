# Set up Automata

## 1. Install

Use a Linux server with Docker, the Compose plugin, and systemd.

```sh
curl -fsSL https://raw.githubusercontent.com/bgwastu/automata/main/install.sh | sudo sh
sudoedit /etc/automata/env
```

Set `INFRA_REPO=owner/repo`. Append `#branch` to follow a branch other than `main`. Set `GITHUB_TOKEN` for private repos and `AUTOMATA_PASSWORD` to unlock encrypted secrets. Keep `/etc/automata/env` readable only by root.

## 2. Configure the dashboard

In the root of the infra repo, create `automata.yml`:

```yaml
dashboard:
  domain: deploy.example.com
  auth: access
```

Put `CLOUDFLARE_API_TOKEN` under `encrypted_env` in this root YAML. The token needs **Cloudflare Tunnel Edit**, **Zone Read**, **DNS Edit**, **Access Apps and Policies Read**, and **Access Organizations, Identity Providers, and Groups Read**. Add **Workers R2 Storage Edit** for backups. Automata also accepts the token from its service environment.

Create a Cloudflare Access application for the dashboard hostname. For password login, set `auth: password` in YAML and `DASHBOARD_PASSWORD` in `/etc/automata/env`. Restart the service after changing its environment. Use `auth: open` only for an isolated dashboard.

## 3. Add your first app

Create `apps/whoami/automata.yml`:

```yaml
image: traefik/whoami:latest
port: 80
domains: [whoami.example.com]
```

For apps you build yourself, put a Compose file or Dockerfile in the app folder. Routes use the main service by default. Specify another with `{ host: api.example.com, service: api, port: 8080 }`.

Run `automata check` in the infra checkout, push to GitHub, then start the service:

```sh
sudo systemctl start automata
```

Open the dashboard to see the first sync. **Preview changes** shows pending deployments, route changes, and Access policy changes. Open **Status** to view Automata’s active sign-in mode, sync state, and schedules.

### Encrypt secrets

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

Grant the account-scoped **Access Apps and Policies Write** permission to the existing `CLOUDFLARE_API_TOKEN`. The same token manages the tunnel, DNS, and Access. **Preview changes** shows what Git proposes, and **Apply sync** confirms policy creation, adoption, edits, and retirement. Automata verifies the policy before publishing a newly protected route.

To adopt an existing application, set `application_id` to its Cloudflare ID. It must cover only this hostname and already match the proposed paths and inline email allowlist. Resolve overlapping applications in Cloudflare before adopting. Automata keeps its own dashboard’s Access application outside this feature.

Automata checks managed policies during sync and repairs drift against the last approved policy. **App → Overview → Routes** shows ownership, and **Status** and **Activity** show checks and repairs. If Automata detects lost protection and cannot repair it, it attempts to pause the affected route through the tunnel. Cloudflare API outages can delay verification, repairs, and route pauses. To pause policy writes while keeping reads and tunnel management, remove the Access write permission from the token.

Remove a managed route and approve the sync to retire management. The Cloudflare Access application remains in place. Include `DATA_DIR/state.json` in host backups to preserve ownership records alongside the Git config.

## Back up and restore

Set `backup: { bucket: my-backups }` in the root file and `backup: true` in each app you want backed up. Automata pauses the app while copying its volumes. The default schedule is 03:00 in the host’s time zone. Customize it with `backup.schedule`, `backup.prefix`, and `backup.keep` in the root file. Apps that need a database dump can use a `backup.before` hook with `backup.service`.

In **Backups → Restore…**, choose **Test restore** to extract and check a disposable copy. **Restore to app** stages the backup, saves an undo copy, and checks app health after applying it. Automata attempts recovery from the undo copy if the restore fails or is interrupted.

## Operate apps

- **Deployments** shows release history and rollback. Automata retains up to five distinct releases. Choose **Resume automatic deploys** after a rollback when you’re ready to follow Git again.
- **Jobs** shows schedules, run history, and logs. Manage schedules through the authenticated `/api/apps/<app>/jobs` API. Jobs run in one-off containers using a deployed service’s image and volumes.
- **Activity** shows recent deploys, backups, restores, and job runs. Expand **Task output** to follow the live stream.
- **Host backups** should include `DATA_DIR/operations.sqlite` for job definitions and run history. Use SQLite’s backup command or copy the database while Automata is stopped.
- **Updates** use signed releases and are enabled by default. Set `self_update: false` to disable them. The weekly cleanup schedule is configurable through `cleanup`.

## Configuration reference

Generate editor schemas with `automata schema root` and `automata schema app`, or use the checked-in [root](../schemas/root.json) and [app](../schemas/app.json) schemas. `automata check` also validates rules across files, such as duplicate hostnames. Run `automata check /path/to/infra --require-secrets` in the service environment to verify the credentials and app secret files.
