# Automata

Automata deploys Docker apps from a GitHub repo to one Linux server, and keeps the server matching the repo.

[Demo](https://automata-demo.wastu.workers.dev) | [Get started](docs/setup.md) | [Configuration](docs/configuration.md) | [Releases](https://github.com/bgwastu/automata/releases)

![The dashboard page of an app, with its live commit, resource use and containers](ui/dashboard-demo.png)

## Quick start

On a Linux server with systemd, Docker, the Compose plugin and OpenSSL 3:

```sh
curl -fsSLo automata-install.sh https://raw.githubusercontent.com/bgwastu/automata/main/install.sh
sudo sh automata-install.sh
```

Set `AUTOMATA_PASSWORD` and `INFRA_REPO=/root/infra` in `/etc/automata/env`. Then create an example repo, check it and start:

```sh
with_env() { sudo systemd-run --wait --pipe --collect --property=EnvironmentFile=/etc/automata/env "$@"; }
with_env /usr/local/bin/automata init /root/infra
with_env /usr/local/bin/automata check /root/infra --deploy
sudo systemctl start automata && sudo automata status
```

The [setup guide](docs/setup.md) continues from here: opening the dashboard, moving the folder to GitHub and deploying on every push.

## An app

Each folder in `apps/` is one app. It holds a Compose file, a Dockerfile, or only this file:

```yaml
# apps/api/automata.yml
source: owner/api                 # build another repo, or use image: for a published one
routes:
  api.example.com: web:8080       # hostname: service:port
env:
  LOG_LEVEL: info
  API_TOKEN: <ciphertext from automata encrypt>
backup: true
```

## Features

- Deploys on push, follows image tags such as `:latest` and `:main`, and puts the previous release back when a new one does not stay up.
- Recreates containers, DNS records and tunnel routes that someone removed by hand.
- Publishes hostnames through a Cloudflare Tunnel, with no open ports, and puts Cloudflare Access in front of them.
- Backs up volumes to Cloudflare R2, encrypted, and test-restores the newest backup every week.
- Checks each pull request, and lists what merging it would redeploy, remove or publish.

The dashboard shows what runs. It can restart an app or retry a failed deploy, and links to GitHub to edit the config. Everything else goes through Git or the [`automata` command](docs/commands.md). A message to Slack or Discord tells you when something fails.

## Before you use it

**Anyone who can push to the infra repo, or to an app's `source` repo, has root on the server.** Automata runs as root, and a Compose file can mount the host. Protect those branches.

Automata manages one server, reads only GitHub, and publishes only through Cloudflare. A deploy recreates the containers it changes, so expect a short interruption.

## Docs

- [Get started](docs/setup.md)
- [Configuration](docs/configuration.md): apps, secrets, jobs, alerts, checks on GitHub
- [Cloudflare](docs/cloudflare.md): hostnames and sign-in
- [Backups](docs/backups.md): schedules, restores, moving to a new server
- [Commands and upgrades](docs/commands.md)

[MIT license](LICENSE). Written with AI help and reviewed by a person.
