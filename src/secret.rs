//! Base64-encoded age files in encrypted_env, using native recipients or a legacy passphrase.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use age::secrecy::{ExposeSecret, SecretString};
use age::x25519::{Identity, Recipient};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};

pub const VAR: &str = "AUTOMATA_PASSWORD";
pub const IDENTITY_VAR: &str = "AUTOMATA_AGE_IDENTITY";
static PASSWORD: OnceLock<Option<String>> = OnceLock::new();
static IDENTITIES: OnceLock<Result<Vec<Identity>, String>> = OnceLock::new();
static CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static CHECK: AtomicBool = AtomicBool::new(false);
static SKIPPED: AtomicBool = AtomicBool::new(false);

fn password() -> Option<SecretString> {
    PASSWORD
        .get_or_init(|| {
            std::env::var(VAR)
                .ok()
                .or_else(|| {
                    let text = std::fs::read_to_string("/etc/automata/env").ok()?;
                    text.lines().find_map(|line| line.strip_prefix("AUTOMATA_PASSWORD=").map(str::to_string))
                })
                .filter(|p| !p.is_empty())
        })
        .clone()
        .map(Into::into)
}

fn identity_path() -> PathBuf {
    std::env::var_os(IDENTITY_VAR).map(PathBuf::from).unwrap_or_else(|| "/etc/automata/age.key".into())
}

fn identities() -> Result<&'static [Identity]> {
    match IDENTITIES.get_or_init(|| load_identities(&identity_path()).map_err(|e| format!("{e:#}"))) {
        Ok(keys) => Ok(keys),
        Err(error) => bail!("{error}"),
    }
}

fn load_identities(path: &Path) -> Result<Vec<Identity>> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::env::var_os(IDENTITY_VAR).is_none() => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(e).with_context(|| format!("opening age identity {}", path.display())),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        bail!("age identity {} must be a private file (0600 or stricter)", path.display());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let keys: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|x| !x.is_empty() && !x.starts_with('#'))
        .map(|x| x.parse::<Identity>().map_err(|_| anyhow::anyhow!("invalid native age identity")))
        .collect::<Result<_>>()?;
    if keys.is_empty() {
        bail!("age identity file has no keys");
    }
    Ok(keys)
}

pub fn generate(path: Option<&Path>) -> Result<Recipient> {
    let default = identity_path();
    let path = path.unwrap_or(&default);
    let identity = Identity::generate();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating age identity {}", path.display()))?;
    writeln!(file, "{}", identity.to_string().expose_secret())?;
    file.sync_all()?;
    Ok(identity.to_public())
}

pub fn recipients(values: &[String]) -> Result<Vec<Recipient>> {
    if values.is_empty() {
        bail!("secrets.recipients must contain at least one age public key");
    }
    values
        .iter()
        .map(|value| {
            value
                .parse::<Recipient>()
                .map_err(|_| anyhow::anyhow!("secrets.recipients requires native age public keys (age1…)"))
        })
        .collect()
}

pub fn enable_check() {
    CHECK.store(true, Ordering::Relaxed);
}

pub fn skipped_in_check() -> bool {
    SKIPPED.load(Ordering::Relaxed)
}

fn missing(message: &str) -> Result<String> {
    if CHECK.load(Ordering::Relaxed) {
        SKIPPED.store(true, Ordering::Relaxed);
        return Ok(String::new());
    }
    bail!("{message}");
}

pub fn decrypt(value: &str) -> Result<String> {
    let value: String = value.split_whitespace().collect();
    if let Some(v) = CACHE.lock().unwrap().get_or_insert_default().get(&value) {
        return Ok(v.clone());
    }
    let bytes = STANDARD.decode(&value).context("not base64")?;
    let decryptor = age::Decryptor::new(bytes.as_slice()).context("not a valid age file")?;
    let mut reader = if decryptor.is_scrypt() {
        let Some(password) = password() else {
            return missing("set AUTOMATA_PASSWORD to read legacy encrypted values");
        };
        let identity = age::scrypt::Identity::new(password);
        decryptor
            .decrypt(std::iter::once(&identity as &dyn age::Identity))
            .context("could not decrypt with AUTOMATA_PASSWORD; check that it is the original password")?
    } else {
        let keys = identities()?;
        if keys.is_empty() {
            return missing("install an age identity to read recipient-encrypted values");
        }
        decryptor
            .decrypt(keys.iter().map(|key| key as &dyn age::Identity))
            .context("could not decrypt with the configured age identities")?
    };
    let mut plain = String::new();
    reader.read_to_string(&mut plain).context("reading encrypted value")?;
    CACHE.lock().unwrap().get_or_insert_default().insert(value, plain.clone());
    Ok(plain)
}

pub fn encrypt(value: &str, recipients: &[Recipient]) -> Result<String> {
    if recipients.is_empty() {
        let password = password().context("set AUTOMATA_PASSWORD or pass public recipients")?;
        return Ok(STANDARD.encode(age::encrypt(&age::scrypt::Recipient::new(password), value.as_bytes())?));
    }
    let encryptor = age::Encryptor::with_recipients(recipients.iter().map(|key| key as &dyn age::Recipient))?;
    let mut result = Vec::new();
    let mut output = encryptor.wrap_output(&mut result)?;
    output.write_all(value.as_bytes())?;
    output.finish()?;
    Ok(STANDARD.encode(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_round_trip() {
        let _ = PASSWORD.set(Some("correct horse battery".into()));
        let enc = encrypt("s3cret $x", &[]).unwrap();
        assert_eq!(decrypt(&enc).unwrap(), "s3cret $x");
        let other = age::encrypt(&age::scrypt::Recipient::new("wrong".to_string().into()), b"x").unwrap();
        assert!(decrypt(&STANDARD.encode(other)).unwrap_err().to_string().contains(VAR));
    }

    #[test]
    fn recipient_ciphertext_works_with_both_recipients() {
        let old = Identity::generate();
        let new = Identity::generate();
        let encoded = encrypt("value", &[old.to_public(), new.to_public()]).unwrap();
        let bytes = STANDARD.decode(encoded).unwrap();
        assert_eq!(age::decrypt(&old, &bytes).unwrap(), b"value");
        assert_eq!(age::decrypt(&new, &bytes).unwrap(), b"value");
    }
}
