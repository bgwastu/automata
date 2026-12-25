# Commands

`automata help` lists everything. These need `sudo` and a running service:

```sh
sudo automata status                        # apps and anything that needs attention
sudo automata sync                          # pull now, retry failed deploys, start stopped apps
sudo automata logs <app>
sudo automata restart <app>
sudo automata deployments <app>             # lists ids for rollback
sudo automata rollback <app> <deployment>   # holds automatic deploys
sudo automata resume <app>
sudo automata backup <app>
sudo automata jobs <app>
sudo automata run <app> <job>
```

These work on any machine:

```sh
automata check [folder | owner/repo]        # validate an infra repo
automata diff <old> <new>                   # what a change would do
automata encrypt                            # encrypt a value for env
```

If `DATA_DIR` is customized, pass the same value: `sudo DATA_DIR=/path automata status`.

## Updates

Automata installs signed releases on its own unless `self_update: false` is set. A version that cannot stay up through three starts is replaced by the previous one and not installed again.

## Server state

`/var/lib/automata` holds `state.json`, `operations.sqlite` with deployment, job and activity history, and `monitoring.sqlite`. To copy a database, use SQLite's backup command or stop Automata first.

## Upgrade from 0.20

- Remove `GITHUB_WEBHOOK_SECRET` from the root `env` **before** you upgrade, or the sync stops until you do. Then delete the webhooks on GitHub and any Access bypass for `/hooks/github`. New commits are found within 10 seconds without them.
- Images with a named tag other than `latest`, such as `main` or `stable`, are now followed. Use a tag with a number or a digest to hold one.
- `image_check` runs every minute by default. It no longer downloads anything to look.

## Upgrade from 0.19

Run the new version's `automata check` on your infra repo before the server gets it. The GitHub action does that once the release is out. Running apps are not redeployed by the upgrade, and an app whose file no longer loads keeps running as it is.

These forms are gone:

| Before | Now |
|---|---|
| `encrypted_env:` | the same values under `env:` |
| `schema_version: 2` | remove it |
| `routes:` as a list | `hostname: service:port` |
| `public_paths:` | `public:` |
| `jobs:` as a list, with `timeout_seconds:` | the job's name as the key, with `timeout: 5m` |
| `automata.yaml`, which was silently ignored | `automata.yml` |
| `automata check --require-secrets` | `--deploy` |

New backups are encrypted, and each app's newest backup is test-restored on Sundays at 05:00.

From 0.16 or earlier, install 0.19 first. A direct upgrade works but drops the deployment history.
