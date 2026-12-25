# Configuration

The infra repo has a root `automata.yml` for the server, and one folder per app under `apps/`. The file must be named `automata.yml`; `automata.yaml` is an error.

Start each file with its schema for completion and hover help. VS Code needs the YAML extension.

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/bgwastu/automata/main/schemas/root.json
# yaml-language-server: $schema=https://raw.githubusercontent.com/bgwastu/automata/main/schemas/app.json
```

## The server

```yaml
# automata.yml
dashboard: automata.example.com    # or {domain: ..., auth: password}
backup: my-backups                 # R2 bucket
access_policies:
  me: "<Cloudflare policy UUID>"
encryption_key:                    # from automata keygen
  public: age1...
  private: <ciphertext>
env:
  CLOUDFLARE_API_TOKEN: <ciphertext>
```

| Setting | Default | |
|---|---|---|
| `dashboard` | local only | Hostname, or `{domain, auth}`. `auth` is `access`, `password` or `open`. |
| `backup` | off | Bucket name, or `{bucket, prefix, schedule, keep, test_restore}`. See [Backups](backups.md). |
| `access_policies` | | Names for reusable Cloudflare Access policies. See [Cloudflare](cloudflare.md). |
| `encryption_key` | | Lets anyone encrypt a value without the password. |
| `image_check` | `0 * * * *` | When to look for new `:latest` images. |
| `cleanup` | `0 4 * * 0` | When to delete dangling images, build cache older than three days, and images of releases that are no longer kept. `false` turns it off. |
| `self_update` | `true` | Install new releases of Automata. |
| `tunnel` | `automata` | Name of the Cloudflare Tunnel. |
| `cloudflare_account` | | Needed when the token can see several accounts. |
| `env` | | `CLOUDFLARE_API_TOKEN`, `DASHBOARD_PASSWORD`, `NOTIFY_WEBHOOK_URL`, `GITHUB_WEBHOOK_SECRET`. All encrypted. |

Schedules are five-field cron expressions in the server's time zone.

## An app

The folder name is the app's name. The folder holds a Compose file or a Dockerfile, or its `automata.yml` names an `image` or a `source`:

```yaml
# apps/whoami/automata.yml: a published image
image: traefik/whoami:latest
volumes: [data:/data]
routes:
  whoami.example.com: 80        # the port is enough with one service
```

```yaml
# apps/api/automata.yml: another repo's Compose file or Dockerfile
source: owner/api               # or owner/api#branch
routes:
  api.example.com: web:8080
```

`source` also takes `{github, branch, commit, path}`, to pin a commit or use a folder of the repo.

`:latest` images are followed. Any other tag, and a digest, stays as written.

A deploy downloads and builds everything before it touches running containers. If that fails, the app keeps running and Automata tries again after 2, 10 and 30 minutes. If the new containers do not stay up, the previous release comes back, and Automata waits for a new commit or `sudo automata sync`.

If containers go missing on the server, Automata recreates them from the release that was running. A container you stopped by hand stays stopped until the next `sudo automata sync`.

### Remove an app or hostname

Delete the folder or the route and push. The containers stop. The volumes stay on the server.

## Variables and secrets

`env` holds plain settings and encrypted values side by side. Apps with only an image or a Dockerfile receive all of them. A Compose file has to pass each one on:

```yaml
services:
  api:
    environment:
      LOG_LEVEL: ${LOG_LEVEL}
      API_TOKEN: ${API_TOKEN:?required}
```

`automata check` warns about a variable that no Compose file mentions. For an app with a `source`, put a `compose.override.yaml` in its infra folder to wire variables without changing that repo. `.env` files in an app folder are not deployed.

To encrypt a value, run this in your clone of the infra repo, type the value, and press Ctrl-D twice:

```sh
automata encrypt
```

It uses the repo's public `encryption_key` and needs no password. `automata init` creates the key. For an existing repo, run `automata keygen` with `AUTOMATA_PASSWORD` set and add its output to the root file. `automata reencrypt` then moves older values to the key. Changing the ciphertext of an app's variables redeploys that app.

The input is kept exactly, including a trailing newline. `printf %s "$value" | automata encrypt` adds none.

`automata` runs on Linux. On a Mac or Windows computer, build it with `cargo install --git https://github.com/bgwastu/automata`, or encrypt with [age](https://github.com/FiloSottile/age): `printf %s "$value" | age -r age1... | base64 | tr -d '\n'`.

## Jobs

```yaml
jobs:
  refresh-cache:
    schedule: "0 * * * *"
    command: node scripts/refresh.js | tee /data/refresh.log
    timeout: 5m
```

Text runs in `sh`. A list such as `["node", "refresh.js"]` runs without a shell. `service` names the Compose service whose image to use, and is needed only when the app has several. `timeout` defaults to `5m`, at most `1h`. `paused: true` keeps the job and stops its schedule.

A job runs in the image that is deployed, and never overlaps itself. Changing jobs or backups does not redeploy the app.

## Alerts

Set `NOTIFY_WEBHOOK_URL` to a Slack or Discord webhook, or anything that accepts a JSON POST. Test it with `sudo automata notify-test`.

You get a message when one of these lasts about a minute, and another when it is over:

- a deploy, image update, job, backup or test restore fails
- a backup is more than three hours late
- an app is unhealthy, or its config is invalid
- the infra repo or the tunnel cannot sync
- the disk is 90% full

## Check every push

`automata init` adds this workflow. It marks mistakes on the line that has them, and in a pull request it lists what merging would do on the run's summary page.

```yaml
# .github/workflows/check.yml
name: check
on: [push, pull_request]
jobs:
  automata:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: bgwastu/automata@main
```

It resolves each app's Compose project as a deploy would, with placeholders for encrypted values. Two inputs check more: `password: ${{ secrets.AUTOMATA_PASSWORD }}` verifies that secrets decrypt, and `token` reads private `source` repos.

The same runs in a terminal: `automata check .`, and `automata diff owner/infra .` for what your local changes would do.

## Deploy the moment you push

Set `GITHUB_WEBHOOK_SECRET` in the root `env` to a long random value, encrypted. Then add a webhook on GitHub, to the infra repo, to each `source` repo, or once for your organization:

- Payload URL: `https://automata.example.com/hooks/github`
- Content type: `application/json`
- Secret: the same value
- Events: pushes. Add packages or workflow runs to pick up a new `:latest` image as soon as it is published.

If Cloudflare Access protects the dashboard, GitHub cannot sign in. Add a second Access application for the path `automata.example.com/hooks/github` with a Bypass policy for everyone. Automata refuses requests without a valid signature.

A webhook only makes things faster. Without one, commits are found within 30 seconds and images on the `image_check` schedule.
