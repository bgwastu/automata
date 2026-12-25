# Automata development

- Run `automata check /path/to/infra` before pushing infra YAML. Use `--deploy` in the service environment to validate Compose and required secrets.
- The watched Git branch defines the desired state. Removing an app or hostname from that branch takes effect on the next sync. Keep volume preservation, Cloudflare Access verification, and protection against incomplete config reads.
- Define recurring jobs in app YAML. Keep the scheduler and run history in SQLite. Preserve automatic tracking of moving image tags (`latest`, `main`, any tag without a number) and local Docker builds.
- Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked` before pushing. `cargo test -- --ignored` needs Docker and runs in CI. Keep generated schemas in sync with `automata schema root` and `automata schema app`, and the demo in step with `demo/contract.json`.
- Use Conventional Commits. For a release, bump the version in `Cargo.toml` and `Cargo.lock`, push the version tag, and wait for the signed GitHub release. For an Apollo rollout, check the live infra state first and verify the running version and sync status over `ssh root@apollo.mesh`.
