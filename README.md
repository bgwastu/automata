# Automata

Automata is a self-hosted GitOps tool that deploys Docker apps from GitHub to your Linux server. It supports Docker Compose, Dockerfiles, and prebuilt images. Push to the watched branch and the server follows.

It suits one person or a small team running a handful of apps on one server, who already use GitHub and Cloudflare and want Git to be the only way to change what runs.

The dashboard is read-only. It shows what is running and what needs attention, with deployment history, live logs, backups, scheduled jobs, and CPU, memory, disk and network use for the host and each app. Changes go through Git, or through the `automata` command on the server.

[Open the demo](https://automata-demo.wastu.workers.dev)

![Automata dashboard showing a sample app's latest deploy, resource use, and containers](ui/dashboard-demo.png)

## What it looks like

```yaml
# apps/api/automata.yml
source: owner/api
routes:
  api.example.com: web:8080
env:
  LOG_LEVEL: info
  API_TOKEN: <ciphertext from automata encrypt>
backup: true
```

Editors complete these files from their schemas, and a [GitHub check](docs/setup.md#check-every-push) marks mistakes before the server sees them.

## What it does

- Deploys on push, and follows `:latest` images. A release that does not stay up is replaced by the previous one.
- Publishes hostnames through a Cloudflare Tunnel, so the server needs no open ports, and protects them with Cloudflare Access.
- Backs up volumes to Cloudflare R2, with test restores.
- Sends a webhook alert when a deploy or backup fails, an app is unhealthy, or the disk is filling up.
- Updates itself with signed releases, and goes back to the previous version if a new one cannot stay up.

## What it is not

Automata manages one server. It has no clusters, no rolling or blue-green releases, no web console that changes things, and no support for Git hosts other than GitHub or ingress other than Cloudflare. A deploy recreates the containers it changes, so expect a short interruption.

## Trust

Automata runs as root and applies whatever the watched branches say. **Anyone who can push to the infra repo, or to an app's `source` repo, effectively has root on the server**, because a Compose file can mount the host or run privileged containers. Protect those branches accordingly.

## Get started

Deploy your first app on a Linux server with Docker and Compose. The [setup guide](docs/setup.md) also covers Cloudflare routes, alerts, R2 backups, and the server commands.

If you're using an AI agent, paste this prompt into an agent with terminal access.

```text
Set up Automata for GitOps deployments on my Linux server using https://raw.githubusercontent.com/bgwastu/automata/main/docs/setup.md. Confirm with me which server to use and which GitHub repo Automata should watch. Keep credentials out of chat and verify the first app is running.
```

[Releases](https://github.com/bgwastu/automata/releases) · [MIT license](LICENSE)

AI-assisted and human-validated.
