//! Passphrase-encrypted Git secrets and private host-local app secrets.

use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use age::{scrypt, secrecy::SecretString};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};

pub const PASSPHRASE_ENV: &str = "AUTOMATA_PASSWORD";
const WORK_FACTOR: u8 = 19;
const CACHE_LIMIT: usize = 512;
static DECRYPTED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
static PASSPHRASE: OnceLock<Option<SecretString>> = OnceLock::new();

fn passphrase() -> Result<&'static SecretString> {
    PASSPHRASE
        .get_or_init(|| std::env::var(PASSPHRASE_ENV).ok().filter(|v| !v.is_empty()).map(Into::into))
        .as_ref()
        .with_context(|| format!("set {PASSPHRASE_ENV} to use encrypted_env"))
}

pub fn encrypt(value: &str) -> Result<String> {
    encrypt_with(value, passphrase()?.clone(), WORK_FACTOR)
}

fn encrypt_with(value: &str, passphrase: SecretString, work: u8) -> Result<String> {
    ensure!(!value.contains('\0'), "secret contains a NUL byte");
    let mut recipient = scrypt::Recipient::new(passphrase);
    recipient.set_work_factor(work);
    Ok(STANDARD.encode(age::encrypt(&recipient, value.as_bytes())?))
}

pub fn read_encrypted(value: &str, require_secret: bool) -> Result<Option<String>> {
    let encoded: String = value.split_whitespace().collect();
    if require_secret && let Some(secret) = DECRYPTED.lock().unwrap().get(&encoded) {
        return Ok(Some(secret.clone()));
    }
    let bytes = STANDARD.decode(&encoded).context("expected a base64-encoded age file")?;
    let file = encrypted_file(&bytes)?;
    if !require_secret {
        return Ok(None);
    }
    let secret = decrypt(file, passphrase()?.clone())?;
    let mut cache = DECRYPTED.lock().unwrap();
    if cache.len() >= CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(encoded, secret.clone());
    Ok(Some(secret))
}

fn encrypted_file(bytes: &[u8]) -> Result<age::Decryptor<&[u8]>> {
    let file = age::Decryptor::new(bytes).context("invalid age ciphertext")?;
    ensure!(file.is_scrypt(), "expected age passphrase ciphertext");
    Ok(file)
}

fn decrypt(file: age::Decryptor<&[u8]>, passphrase: SecretString) -> Result<String> {
    let mut identity = scrypt::Identity::new(passphrase);
    identity.set_max_work_factor(WORK_FACTOR);
    let mut reader = file
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .context("could not decrypt with AUTOMATA_PASSWORD")?;
    let mut secret = String::new();
    reader.read_to_string(&mut secret).context("reading encrypted value")?;
    ensure!(!secret.contains('\0'), "secret contains a NUL byte");
    Ok(secret)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_ciphertext_uses_passphrase_and_preserves_the_exact_value() {
        let plaintext = "first line\nsecond $line\n";
        let password = SecretString::from("a test passphrase".to_string());
        let ciphertext = encrypt_with(plaintext, password.clone(), 4).unwrap();
        assert_ne!(ciphertext, encrypt_with(plaintext, password.clone(), 4).unwrap());
        assert_eq!(read_encrypted(&ciphertext, false).unwrap(), None);
        let encoded = STANDARD.decode(ciphertext).unwrap();
        assert!(decrypt(encrypted_file(&encoded).unwrap(), "wrong passphrase".to_string().into()).is_err());
        assert_eq!(decrypt(encrypted_file(&encoded).unwrap(), password).unwrap(), plaintext);
        let identity = age::x25519::Identity::generate();
        let recipient_encrypted = STANDARD.encode(age::encrypt(&identity.to_public(), b"value").unwrap());
        assert!(read_encrypted(&recipient_encrypted, false).is_err());
        assert!(read_encrypted("bad ciphertext", false).is_err());
    }
}
