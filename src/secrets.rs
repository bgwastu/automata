//! Host-local app secrets. Values are literal or JSON-quoted and are never included in errors.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};

pub fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn read(dir: &Path, app: &str) -> Result<BTreeMap<String, String>> {
    let directory = std::fs::symlink_metadata(dir).with_context(|| format!("opening {}", dir.display()))?;
    ensure!(
        directory.is_dir() && directory.permissions().mode() & 0o077 == 0,
        "{} must be a private directory (0700 or stricter)",
        dir.display()
    );

    let path = dir.join(format!("{app}.env"));
    let metadata = std::fs::symlink_metadata(&path).with_context(|| format!("opening {}", path.display()))?;
    let private_file =
        |m: &std::fs::Metadata| m.is_file() && m.uid() == directory.uid() && m.permissions().mode() & 0o077 == 0;
    ensure!(
        private_file(&metadata),
        "{} must be a private regular file (0600 or stricter) owned by the directory owner",
        path.display()
    );
    let mut file = std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    let opened = file.metadata()?;
    ensure!(
        private_file(&opened) && (opened.dev(), opened.ino()) == (metadata.dev(), metadata.ino()),
        "{} changed while opening it",
        path.display()
    );
    let mut text = String::new();
    file.read_to_string(&mut text).with_context(|| format!("reading {}", path.display()))?;
    parse(&text).with_context(|| format!("reading {}", path.display()))
}

fn parse(text: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let number = index + 1;
        let (name, value) = line.split_once('=').with_context(|| format!("line {number}: expected NAME=value"))?;
        let name = name.trim_end();
        ensure!(valid_name(name), "line {number}: invalid variable name");
        let value: String = if value.starts_with('"') {
            serde_json::from_str(value)
                .map_err(|_| anyhow::anyhow!("line {number}: invalid quoted value for {name}"))?
        } else {
            value.into()
        };
        ensure!(!value.contains('\0'), "line {number}: {name} contains a NUL byte");
        ensure!(values.insert(name.into(), value).is_none(), "line {number}: duplicate variable {name}");
    }
    Ok(values)
}
