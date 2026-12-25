# Backups

Give the Cloudflare token **Workers R2 Storage Edit**, set `backup: my-backups` in the root file, and `backup: true` on each app.

The app is paused while its volumes are copied, which can take up to 15 minutes for large ones. Use a hook for an app that should dump its database first; it then keeps running during the copy:

```yaml
backup:
  hook: {service: db, command: pg_dump -U app app > /var/lib/postgresql/data/backup.sql}
```

| Setting | Default | |
|---|---|---|
| root `schedule` | `0 3 * * *` | An app can set its own. |
| root `keep` | `{daily: 7, weekly: 4, monthly: 6}` | R2 deletes backups by age, whether or not newer ones arrive. |
| root `prefix` | | Folder in the bucket, so servers can share one. |
| root `test_restore` | `0 5 * * 0` | When to restore each app's newest backup into a throwaway volume. `false` turns it off. |
| app `mode` | `pause` | `live` copies without pausing. Only for files that are never written mid-change. |

A backup holds the app's Compose volumes. It leaves out writable bind mounts, external volumes and unnamed volumes, and Automata warns about each one it finds.

The dashboard and `automata check` point out apps whose volumes have no backup. Write `backup: false` for an app that needs none.

If the server was off when a backup was due, it runs when Automata starts.

## Encryption

Backups are encrypted with `AUTOMATA_PASSWORD` before they leave the server. Keep a copy of the password elsewhere: without it, a backup cannot be read. If you change it, keep the old one for as long as you keep backups made with it.

A backup is an [age](https://github.com/FiloSottile/age) file that you can open without Automata:

```sh
age -d 20261225T200000Z.tar.gz.age | tar -xz
```

Backups made by 0.19 and earlier are not encrypted. They can still be restored.

## Restore

```sh
sudo automata snapshots <app>
sudo automata test-restore <app> <snapshot>
sudo automata restore <app> <snapshot>
```

`restore` stops the app, uploads its current volumes as a backup, replaces them, and starts the app. If the app does not come up healthy, the volumes from before return.

## Move to a new server

Install Automata with the same `AUTOMATA_PASSWORD` and `INFRA_REPO`, let the apps deploy, then restore each one.
