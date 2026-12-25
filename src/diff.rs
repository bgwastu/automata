//! `automata diff`: what a change to an infra repo would do to the server.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};

use crate::check::{Scratch, folder};
use crate::config::{self, App, Config};

/// Compare two infra folders, or `owner/repo[#branch]`, and print the result as Markdown.
pub async fn run(old: &str, new: &str) -> Result<()> {
    let scratch = Scratch::new()?;
    let mut configs = Vec::new();
    for target in [old, new] {
        let dir = folder(&scratch, target).await?;
        configs.push(config::load_checked(&dir, false).with_context(|| target.to_string())?);
    }
    let changes = compare(&configs[0], &configs[1]);
    if changes.is_empty() {
        println!("Nothing on the server changes.");
    }
    for change in changes {
        println!("- {change}");
    }
    Ok(())
}

fn compare(old: &Config, new: &Config) -> Vec<String> {
    let index = |config: &Config| -> BTreeMap<String, App> {
        config.apps.iter().map(|app| (app.name.clone(), app.clone())).collect()
    };
    let (before, after) = (index(old), index(new));
    let mut out = Vec::new();
    for (name, app) in &after {
        match before.get(name) {
            Some(previous) => out.extend(changed(previous, app).into_iter().map(|what| format!("**{name}** {what}"))),
            // It was broken before, so what runs now is not known here.
            None if old.invalid.contains_key(name) => out.push(format!("**{name}** loads again and deploys")),
            None => out.push(format!("**{name}** is new{}", published(app))),
        }
    }
    for name in new.invalid.keys() {
        out.push(format!("**{name}** has mistakes, so it stays as it is"));
    }
    for name in before.keys().filter(|name| !after.contains_key(*name) && !new.invalid.contains_key(*name)) {
        out.push(format!("**{name}** is **removed**: its containers stop, and its volumes stay"));
    }
    for (what, differs) in [
        ("The dashboard's address or sign-in changes", old.dashboard != new.dashboard),
        ("The tunnel changes", old.tunnel != new.tunnel || old.cloudflare_account != new.cloudflare_account),
        ("Backups go elsewhere or follow another schedule", old.backup != new.backup),
        ("Updates of Automata itself are turned on or off", old.self_update != new.self_update),
    ] {
        if differs {
            out.push(what.into());
        }
    }
    out
}

fn published(app: &App) -> String {
    let hosts: Vec<_> = app.domains.iter().map(|d| exposure(app, &d.host)).collect();
    if hosts.is_empty() { String::new() } else { format!(", at {}", hosts.join(", ")) }
}

/// A hostname, and whether Automata puts a sign-in in front of it.
fn exposure(app: &App, host: &str) -> String {
    match app.access.get(host) {
        None => format!("{host} (no sign-in from Automata)"),
        Some(spec) if spec.protect == ["/"] && spec.public_paths.is_empty() => format!("{host} (sign-in)"),
        Some(_) => format!("{host} (sign-in on some paths)"),
    }
}

fn changed(old: &App, new: &App) -> Vec<String> {
    let mut out = Vec::new();
    if old.hash != new.hash {
        let mut why = Vec::new();
        let env = |app: &App| -> BTreeMap<String, String> {
            app.env.plain.iter().chain(&app.env.encrypted).map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let (a, b) = (env(old), env(new));
        let keys: Vec<_> = a
            .keys()
            .chain(b.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|key| a.get(*key) != b.get(*key))
            .cloned()
            .collect();
        if old.files != new.files {
            why.push("its files".to_string());
        }
        if old.source != new.source {
            why.push("its source".into());
        }
        if old.image != new.image {
            why.push("its image".into());
        }
        if old.volumes != new.volumes {
            why.push("its volumes".into());
        }
        if old.domains != new.domains {
            why.push("its routes".into());
        }
        if !keys.is_empty() {
            why.push(format!("env {}", keys.join(", ")));
        }
        out.push(format!("**redeploys**: {} changed", why.join(", ")));
    }
    let hosts = |app: &App| app.domains.iter().map(|d| d.host.clone()).collect::<BTreeSet<_>>();
    let (a, b) = (hosts(old), hosts(new));
    out.extend(b.difference(&a).map(|host| format!("is published at {}", exposure(new, host))));
    out.extend(a.difference(&b).map(|host| format!("is no longer at {host}")));
    for host in a.intersection(&b) {
        let access = (old.access.get(host) != new.access.get(host), new.unmanaged.contains(host));
        match access {
            (true, true) => out.push(format!("no longer manages Cloudflare Access for {host}")),
            (true, false) => out.push(format!("changes who can reach {}", exposure(new, host))),
            _ => {}
        }
    }
    if old.backup != new.backup {
        out.push(match (&old.backup, &new.backup) {
            (_, None) => "is **no longer backed up**".into(),
            (None, Some(backup)) => format!("is backed up at `{}`", backup.schedule),
            _ => "changes how it is backed up".into(),
        });
    }
    if old.jobs != new.jobs {
        out.push("changes its jobs".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_described_by_what_it_does() {
        let root = std::env::temp_dir().join(format!("automata-diff-test-{}", std::process::id()));
        let load = |name: &str, apps: &[(&str, &str)]| {
            let dir = root.join(name);
            for (app, text) in apps {
                std::fs::create_dir_all(dir.join("apps").join(app)).unwrap();
                std::fs::write(dir.join("apps").join(app).join("automata.yml"), text).unwrap();
            }
            let policy = "abcdabcd-1111-2222-3333-123456789abc";
            std::fs::write(dir.join("automata.yml"), format!("backup: bkp\naccess_policies: {{me: {policy}}}\n"))
                .unwrap();
            config::load_checked(&dir, false).unwrap()
        };
        let old = load(
            "old",
            &[
                ("web", "image: a:1\nenv: {A: 1, B: 1}\nroutes: {w.example.com: {to: 80, access: me}}\nbackup: true\n"),
                ("same", "image: a\n"),
                ("gone", "image: a\n"),
                ("broken", "image: a\n"),
            ],
        );
        let new = load(
            "new",
            &[
                ("web", "image: a:2\nenv: {A: 1, C: 1}\nroutes: {w.example.com: {to: 80, access: false}}\n"),
                ("same", "image: a\n"),
                ("broken", "imag: a\n"),
                ("api", "image: a\nroutes: {api.example.com: 80}\n"),
            ],
        );
        assert_eq!(
            compare(&old, &new),
            [
                "**api** is new, at api.example.com (no sign-in from Automata)",
                "**web** **redeploys**: its image, env B, C changed",
                "**web** no longer manages Cloudflare Access for w.example.com",
                "**web** is **no longer backed up**",
                "**broken** has mistakes, so it stays as it is",
                "**gone** is **removed**: its containers stop, and its volumes stay",
            ]
        );
        assert!(compare(&old, &old).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}
