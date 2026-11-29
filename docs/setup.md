# Set up Automata

## 1. Install

Use a Linux server with Docker, the Compose plugin, and systemd.

```sh
curl -fsSL https://raw.githubusercontent.com/bgwastu/automata/main/install.sh | sudo sh
sudoedit /etc/automata/env
```

Set `INFRA_REPO=owner/repo`. Append `#branch` to follow a branch other than `main`. Set `GITHUB_TOKEN` for private repos and `AUTOMATA_PASSWORD` if you use passphrase-encrypted secrets.

## 2. Configure the dashboard

In the root of the infra repo, create `automata.yml`:

```yaml
dashboard:
  domain: deploy.example.com
  auth: access
encrypted_env:
  CLOUDFLARE_API_TOKEN: <encrypted token>
```

Run `sudo automata encrypt` on the server, passing the token on stdin. Paste the output into the YAML. The token needs **Cloudflare Tunnel Edit**, **Zone Read**, **DNS Edit**, **Access Apps and Policies Read**, and **Access Organizations, Identity Providers, and Groups Read**. Add **Workers R2 Storage Edit** for backups.

Create a Cloudflare Access application for the dashboard hostname. For password login instead, set `auth: password` and encrypt `DASHBOARD_PASSWORD` in the same root file. Use `auth: open` only for an isolated dashboard.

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

Open the dashboard to see the first sync. **Preview changes** shows pending deployments and route changes. Applying the preview is required for removals. Configure app Access policies in Cloudflare Zero Trust and review them under **App → Overview → Routes**. Open **Status** to view Automata’s active sign-in mode, sync state, and schedules.

### Preview Access policies

Use a test infra checkout to preview an Access policy on an exact hostname:

```yaml
domains:
  - host: app.example.com
    access:
      allow_emails: [owner@example.com]
      protect: ["/"]
      public_paths: ["/api", "/api/*"]
```

`protect: ["/"]` covers the entire hostname. List individual sections such as `/admin` to scope protection. The separate `/api` and `/api/*` exceptions cover the endpoint and its subpaths. Add `application_id` to compare an existing self-hosted Cloudflare Access application. **Preview changes** reads Access using the existing token and shows a policy comparison. A config containing an Access proposal stays in preview until you remove the `access` block. Keep these proposals on a test checkout while preview is the only supported operation.

## Back up and restore

Set `backup: { bucket: my-backups }` in the root file and `backup: true` in each app you want backed up. Automata pauses the app while copying its volumes. The default schedule is 03:00 in the host’s time zone. Customize it with `backup.schedule`, `backup.prefix`, and `backup.keep` in the root file. Apps that need a database dump can use a `backup.before` hook with `backup.service`.

In **Backups → Restore…**, choose **Test restore** to extract and check a disposable copy. **Restore to app** stages the backup, saves an undo copy, and checks app health after applying it. Automata attempts recovery from the undo copy if the restore fails or is interrupted.

## Operate apps

- **Deployments** shows release history and rollback. Automata retains up to five distinct releases. Choose **Resume automatic deploys** after a rollback when you’re ready to follow Git again.
- **Jobs** shows schedules, run history, and logs. Manage schedules through the authenticated `/api/apps/<app>/jobs` API. Jobs run in one-off containers using a deployed service’s image and volumes.
- **Activity** shows recent deploys, backups, restores, and job runs. Expand **Task output** to follow the live stream.
- **Host backups** should include `DATA_DIR/operations.sqlite` for job definitions and run history. Use SQLite’s backup command or copy the database while Automata is stopped.
- **Updates** use signed releases and are enabled by default. Set `self_update: false` to disable them. The weekly cleanup schedule is configurable through `cleanup`.

## Encrypt from your laptop

Run `sudo automata age-keygen` on the server and put the printed public key in the root YAML under `secrets.recipients`. Keep the private key at `/etc/automata/age.key` or set `AUTOMATA_AGE_IDENTITY` to a custom path in the service environment. Back up the key separately.

On your laptop, pass the secret to `automata encrypt --config /path/to/infra` on stdin. Add the result under `encrypted_env`. Existing passphrase-encrypted values work alongside age recipient keys.

## Configuration reference

Generate editor schemas with `automata schema root` and `automata schema app`, or use the checked-in [root](../schemas/root.json) and [app](../schemas/app.json) schemas. `automata check` also validates rules across files, such as duplicate hostnames.
