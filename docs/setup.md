# Get started

You need a Linux server with systemd, Docker, the Docker Compose plugin and OpenSSL 3. This guide starts with one app and a dashboard you reach over SSH.

## Install

```sh
sudo docker info
sudo docker compose version
curl -fsSLo automata-install.sh https://raw.githubusercontent.com/bgwastu/automata/main/install.sh
sudo sh automata-install.sh
```

The installer verifies the release signature. Running it again upgrades Automata and restarts it.

Edit `/etc/automata/env`, which only root can read:

- `AUTOMATA_PASSWORD` unlocks your secrets and backups. Use the output of `openssl rand -base64 24` and keep a copy somewhere else. Without it, neither can be read.
- `INFRA_REPO=/root/infra` starts from a local folder.

## Run the first app

```sh
with_env() { sudo systemd-run --wait --pipe --collect --property=EnvironmentFile=/etc/automata/env "$@"; }

with_env /usr/local/bin/automata init /root/infra
with_env /usr/local/bin/automata check /root/infra --deploy && sudo systemctl start automata
```

`init` prints the dashboard password once. Save it.

On your computer, forward the dashboard port and open <http://127.0.0.1:8080>:

```sh
ssh -N -L 127.0.0.1:8080:127.0.0.1:8080 user@server
```

**whoami** should be running. `sudo automata status` shows the same on the server, and `sudo journalctl -u automata -n 50` shows startup errors.

## Move to GitHub

Push the folder to a GitHub repo, set `INFRA_REPO=owner/repo` in `/etc/automata/env`, and restart Automata. Add `#branch` to watch a branch other than `main`. For private repos, set `GITHUB_TOKEN` to a fine-grained token that can read their contents.

Automata looks for new commits every 30 seconds. To start a deploy the moment you push, [add a webhook](configuration.md#deploy-the-moment-you-push).

## Next

- [Configuration](configuration.md): add apps, secrets and jobs
- [Cloudflare](cloudflare.md): publish hostnames, and the dashboard
- [Backups](backups.md)

## Use an AI agent

Paste this into an agent with terminal access:

```text
Set up Automata for GitOps deployments on my Linux server using https://raw.githubusercontent.com/bgwastu/automata/main/docs/setup.md. Confirm with me which server to use and which GitHub repo Automata should watch. Keep credentials out of chat and verify the first app is running.
```
