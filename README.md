# Automata

Automata is a self-hosted GitOps tool that deploys Docker apps from GitHub to your Linux server. It supports Docker Compose, Dockerfiles, and prebuilt images.

The read-only dashboard shows the running deployment for each app, with Git commit subjects, image tags, and deployment history. It also provides live logs, backups, and scheduled jobs.

Monitoring tracks host CPU, memory, root disk, and network traffic. Drill down from the host to an app, Compose service, or container. Deployment and restart markers help correlate changes with resource usage. The live view updates every five seconds. Automata keeps one hour of live samples, 48 hours of 30-second summaries, and 30 days of five-minute summaries on the host.

[Open the demo](https://automata-demo.wastu.workers.dev)

![Automata dashboard showing a sample app's routes, deployment, and containers](ui/dashboard-demo.png)

## Get started

Deploy your first app on a Linux server with Docker and Compose. The guide also covers Cloudflare routes, R2 backups, and manual operations on the server. [Setup guide](docs/setup.md)

If you're using an AI agent, paste this prompt into an agent with terminal access.

```text
Set up Automata for GitOps deployments on my Linux server using https://raw.githubusercontent.com/bgwastu/automata/main/docs/setup.md. Confirm with me which server to use and which GitHub repo Automata should watch. Keep credentials out of chat and verify the first app is running.
```

[Releases](https://github.com/bgwastu/automata/releases) · [MIT license](LICENSE)

AI-assisted and human-validated.
