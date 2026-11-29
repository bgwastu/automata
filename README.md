<p align="center"><img src="ui/automata-icon.png" width="76" height="76" alt=""></p>

<h1 align="center">Automata</h1>

<p align="center"><strong>Self-hosted deployments for Docker apps.</strong></p>

<p align="center">
<a href="https://github.com/bgwastu/automata/releases/latest"><img src="https://img.shields.io/github/v/release/bgwastu/automata?label=release" alt="Latest release"></a> <a href="https://github.com/bgwastu/automata/actions/workflows/ci.yml"><img src="https://github.com/bgwastu/automata/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a> <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-235841" alt="MIT license"></a> <a href="docs/setup.md"><img src="https://img.shields.io/badge/platform-Linux-235841" alt="Linux"></a>
</p>

Automata watches a GitHub repo and deploys Docker apps to your Linux server. The dashboard puts container logs, deploys, backups, and scheduled jobs in one place.

**[Open the read-only demo](https://automata-demo.wastu.workers.dev)** to explore the dashboard with sample apps and logs.

![Automata dashboard showing a fictional Studio API deployment, its Cloudflare Access status, and its running containers](ui/dashboard-demo.png)

## Get started

Follow the [setup guide](docs/setup.md) to deploy your first app on a Linux server with Docker and Compose. Builds are available for x86-64 and ARM64.

**Using an AI agent?** Paste this into an agent with terminal access:

```text
Set up Automata on my Linux server using https://raw.githubusercontent.com/bgwastu/automata/main/docs/setup.md. Confirm the server and repo with me, keep credentials out of chat, and verify the first app is running.
```

## Features

- **Deploy from Git** with Docker Compose, a Dockerfile, or a prebuilt image. Automata checks container health and can track `:latest` images.
- **Inspect and roll back releases** with live container logs, saved deploy output, and rollback to retained images.
- **Publish apps through Cloudflare Tunnel** with automatic DNS and per-host Cloudflare Access status.
- **Back up and restore Docker volumes** with scheduled Cloudflare R2 snapshots and application-aware backup modes.
- **Run scheduled jobs** using a deployed service’s image. Manage them through the API and view schedules, run history, and logs in the dashboard.
- **Keep encrypted secrets in Git.** One server-side passphrase unlocks the repo. Validate the config with `automata check`.

[Download a release](https://github.com/bgwastu/automata/releases) or read the [MIT license](LICENSE).

AI-assisted and human-validated.
