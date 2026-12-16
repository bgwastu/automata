//! Passphrase-encrypted secrets stored in Git.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use age::scrypt;
use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};

pub const PASSPHRASE_ENV: &str = "AUTOMATA_PASSWORD";
/// scrypt cost, as log2. 19 needs 512 MB of memory per value, which is what a guessable
/// passphrase needs. A long one is out of reach of guessing already, so 32 MB is enough.
const MAX_WORK_FACTOR: u8 = 19;
const STRONG_WORK_FACTOR: u8 = 15;
const STRONG_LENGTH: usize = 20;
const CACHE_LIMIT: usize = 512;
static DECRYPTED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
static PASSPHRASE: OnceLock<Option<SecretString>> = OnceLock::new();

fn passphrase() -> Result<&'static SecretString> {
    PASSPHRASE
        .get_or_init(|| std::env::var(PASSPHRASE_ENV).ok().filter(|v| !v.is_empty()).map(Into::into))
        .as_ref()
        .with_context(|| format!("set {PASSPHRASE_ENV} to use encrypted_env"))
}

fn strong(passphrase: &SecretString) -> bool {
    passphrase.expose_secret().chars().count() >= STRONG_LENGTH
}

pub fn encrypt(value: &str) -> Result<String> {
    let passphrase = passphrase()?;
    if !strong(passphrase) {
        eprintln!(
            "warning: {PASSPHRASE_ENV} is under {STRONG_LENGTH} characters, so each value needs 512 MB to decrypt. \
             Use a long random passphrase."
        );
    }
    let work = if strong(passphrase) { STRONG_WORK_FACTOR } else { MAX_WORK_FACTOR };
    encrypt_with(value, passphrase.clone(), work)
}

pub(crate) fn encrypt_with(value: &str, passphrase: SecretString, work: u8) -> Result<String> {
    ensure!(!value.contains('\0'), "secret contains a NUL byte");
    let mut recipient = scrypt::Recipient::new(passphrase);
    recipient.set_work_factor(work);
    Ok(STANDARD.encode(age::encrypt(&recipient, value.as_bytes())?))
}

pub fn read_encrypted(value: &str, require_secret: bool) -> Result<Option<String>> {
    let encoded: String = value.split_whitespace().collect();
    let bytes = STANDARD.decode(&encoded).context("expected a base64-encoded age file")?;
    let file = encrypted_file(&bytes)?;
    if !require_secret {
        return Ok(None);
    }
    // Held while decrypting, so concurrent config loads never multiply the memory cost.
    let mut cache = DECRYPTED.lock().unwrap();
    if let Some(secret) = cache.get(&encoded) {
        return Ok(Some(secret.clone()));
    }
    let secret = decrypt(file, passphrase()?.clone())?;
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
    identity.set_max_work_factor(MAX_WORK_FACTOR);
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

/// Whether a setting is a value from `encrypt`: an age passphrase file in base64.
pub fn is_encrypted(value: &str) -> bool {
    // Whole 3-byte groups of the header, so their base64 does not depend on what follows.
    let header = STANDARD.encode(&b"age-encryption.org/v1\n-> scrypt "[..30]);
    value.split_whitespace().collect::<String>().starts_with(&header)
}

/// The scrypt cost written in an age file's header.
fn work_factor(encoded: &str) -> Option<u8> {
    let bytes = STANDARD.decode(encoded).ok()?;
    let header = String::from_utf8_lossy(bytes.get(..bytes.len().min(200))?);
    header.lines().find_map(|line| line.strip_prefix("-> scrypt "))?.split(' ').nth(1)?.parse().ok()
}

/// Replace `old` in `text`, ignoring the line breaks and indentation YAML may put inside it.
fn replace_folded(text: &str, old: &str, new: &str) -> Option<String> {
    let mut wanted = old.chars();
    let first = wanted.next()?;
    text.match_indices(first).find_map(|(start, _)| {
        let mut rest = old.chars();
        let mut next = rest.next();
        for (offset, found) in text[start..].char_indices() {
            if found.is_whitespace() {
                continue;
            }
            if Some(found) != next {
                return None;
            }
            next = rest.next();
            if next.is_none() {
                let end = start + offset + found.len_utf8();
                return Some(format!("{}{new}{}", &text[..start], &text[end..]));
            }
        }
        None
    })
}

/// Rewrite every expensive encrypted value under an infra folder with the cheaper cost.
pub fn reencrypt(root: &Path) -> Result<usize> {
    let passphrase = passphrase()?;
    ensure!(
        strong(passphrase),
        "{PASSPHRASE_ENV} is under {STRONG_LENGTH} characters, so values keep the higher cost. \
         Choose a longer passphrase first."
    );
    let mut files = vec![root.join("automata.yml")];
    ensure!(files[0].is_file(), "{} has no automata.yml", root.display());
    if let Ok(apps) = std::fs::read_dir(root.join("apps")) {
        for app in apps {
            let file = app?.path().join("automata.yml");
            if file.is_file() {
                files.push(file);
            }
        }
    }
    files.sort();
    let mut count = 0;
    for file in files {
        let mut text = std::fs::read_to_string(&file)?;
        let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).with_context(|| file.display().to_string())?;
        let values = ["env", "encrypted_env"]
            .iter()
            .filter_map(|key| yaml.get(key).and_then(|v| v.as_mapping()))
            .flat_map(|values| values.values().filter_map(|v| v.as_str()))
            .filter(|value| is_encrypted(value));
        let mut changed = false;
        for value in values {
            let old: String = value.split_whitespace().collect();
            if work_factor(&old).is_some_and(|factor| factor <= STRONG_WORK_FACTOR) {
                continue;
            }
            let secret = read_encrypted(&old, true).with_context(|| file.display().to_string())?;
            let new =
                encrypt_with(&secret.context("secret was not decrypted")?, passphrase.clone(), STRONG_WORK_FACTOR)?;
            text = replace_folded(&text, &old, &new)
                .with_context(|| format!("could not find a value again in {}", file.display()))?;
            changed = true;
            count += 1;
        }
        if changed {
            std::fs::write(&file, text)?;
        }
    }
    Ok(count)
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

    #[test]
    fn reencryption_reads_the_cost_and_replaces_folded_values() {
        let password = SecretString::from("a test passphrase".to_string());
        let ciphertext = encrypt_with("x", password, 4).unwrap();
        assert_eq!(work_factor(&ciphertext), Some(4));
        assert!(is_encrypted(&ciphertext) && !is_encrypted("plain value"));
        let text = "encrypted_env:\n  A: >-\n    abc\n    def\n  B: abz\n";
        assert_eq!(replace_folded(text, "abcdef", "NEW").unwrap(), "encrypted_env:\n  A: >-\n    NEW\n  B: abz\n");
        assert!(replace_folded(text, "missing", "NEW").is_none());
    }
}
