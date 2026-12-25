//! Secrets stored in Git as age files in base64.
//!
//! A value is encrypted either with AUTOMATA_PASSWORD, or for the public key in the root
//! `encryption_key`, which anyone can do without the password. The private half of that key sits
//! next to it, encrypted with the password, so the password alone still unlocks everything.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use age::secrecy::{ExposeSecret, SecretString};
use age::{scrypt, x25519};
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
/// Unlocked encryption keys by public key, each with its private half as stored in Git. Releases
/// that were deployed with an earlier key still need it.
static KEYS: Mutex<BTreeMap<String, (x25519::Identity, String)>> = Mutex::new(BTreeMap::new());
const KEYS_FILE: &str = "encryption-keys.json";

fn passphrase() -> Result<&'static SecretString> {
    PASSPHRASE
        .get_or_init(|| std::env::var(PASSPHRASE_ENV).ok().filter(|v| !v.is_empty()).map(Into::into))
        .as_ref()
        .with_context(|| format!("set {PASSPHRASE_ENV} to decrypt secrets"))
}

fn strong(passphrase: &SecretString) -> bool {
    passphrase.expose_secret().chars().count() >= STRONG_LENGTH
}

/// Encrypt with AUTOMATA_PASSWORD.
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

/// Encrypt for a public `encryption_key`. Needs no password.
pub fn encrypt_for(public: &str, value: &str) -> Result<String> {
    ensure!(!value.contains('\0'), "secret contains a NUL byte");
    Ok(STANDARD.encode(age::encrypt(&recipient(public)?, value.as_bytes())?))
}

fn recipient(public: &str) -> Result<x25519::Recipient> {
    public.parse().map_err(|error| anyhow::anyhow!("encryption_key.public is not an age public key: {error}"))
}

/// A new key pair: the public half, and the private half encrypted with AUTOMATA_PASSWORD.
pub fn generate_key() -> Result<(String, String)> {
    let identity = x25519::Identity::generate();
    Ok((identity.to_public().to_string(), encrypt(identity.to_string().expose_secret())?))
}

/// Check an `encryption_key`, and make it available for decrypting when `decrypt` is set.
pub fn unlock(public: &str, private: &str, decrypt: bool) -> Result<()> {
    recipient(public)?;
    let private: String = private.split_whitespace().collect();
    ensure!(
        private.starts_with(&header("scrypt")),
        "encryption_key.private must be the encrypted value from `automata keygen`"
    );
    if !decrypt || KEYS.lock().unwrap().get(public).is_some_and(|(_, known)| *known == private) {
        return Ok(());
    }
    let secret = read_encrypted(&private, true)?.context("the key was not decrypted")?;
    let identity: x25519::Identity =
        secret.trim().parse().map_err(|error| anyhow::anyhow!("encryption_key.private is not an age key: {error}"))?;
    ensure!(identity.to_public().to_string() == public, "encryption_key.public and private are not a pair");
    KEYS.lock().unwrap().insert(public.into(), (identity, private));
    Ok(())
}

/// Keep the unlocked keys, still encrypted, so retained releases work before the infra repo is
/// read again and after the key in it is replaced.
pub fn save_keys(data: &Path) -> Result<()> {
    let keys: BTreeMap<String, String> =
        KEYS.lock().unwrap().iter().map(|(public, (_, private))| (public.clone(), private.clone())).collect();
    let bytes = serde_json::to_vec_pretty(&keys)?;
    let path = data.join(KEYS_FILE);
    if keys.is_empty() || std::fs::read(&path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    crate::ctx::replace_file(&path, &bytes).with_context(|| format!("saving {}", path.display()))
}

pub fn load_keys(data: &Path) {
    let Ok(bytes) = std::fs::read(data.join(KEYS_FILE)) else { return };
    match serde_json::from_slice::<BTreeMap<String, String>>(&bytes) {
        Ok(keys) => {
            for (public, private) in keys {
                if let Err(error) = unlock(&public, &private, true) {
                    tracing::warn!("encryption key {public}: {error:#}");
                }
            }
        }
        Err(error) => tracing::warn!("reading {KEYS_FILE}: {error}"),
    }
}

/// The public `encryption_key` of the infra repo that holds `dir`, if it has one.
pub fn repo_key(dir: &Path) -> Result<Option<String>> {
    let dir = std::path::absolute(dir)?;
    for dir in dir.ancestors() {
        let Ok(text) = std::fs::read_to_string(dir.join("automata.yml")) else { continue };
        let yaml: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&text).with_context(|| dir.join("automata.yml").display().to_string())?;
        if let Some(public) = yaml.get("encryption_key").and_then(|key| key.get("public")).and_then(|v| v.as_str()) {
            return Ok(Some(public.into()));
        }
    }
    Ok(None)
}

/// Encrypt a backup with AUTOMATA_PASSWORD, so it can be read without the infra repo:
/// `age -d backup.tar.gz.age | tar -xz`.
pub fn encrypt_stream<W: Write>(out: W) -> Result<age::stream::StreamWriter<W>> {
    let passphrase = passphrase()?;
    let mut recipient = scrypt::Recipient::new(passphrase.clone());
    recipient.set_work_factor(if strong(passphrase) { STRONG_WORK_FACTOR } else { MAX_WORK_FACTOR });
    Ok(age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?.wrap_output(out)?)
}

/// Read a backup. Those from 0.19 and earlier are not encrypted.
pub fn decrypt_stream(mut file: std::fs::File) -> Result<Box<dyn Read + Send>> {
    use std::io::Seek;
    let mut magic = [0u8; 4];
    let encrypted = file.read_exact(&mut magic).is_ok() && &magic == b"age-";
    file.rewind()?;
    if !encrypted {
        return Ok(Box::new(file));
    }
    let mut identity = scrypt::Identity::new(passphrase()?.clone());
    identity.set_max_work_factor(MAX_WORK_FACTOR);
    let reader = age::Decryptor::new_buffered(std::io::BufReader::new(file))
        .context("invalid encrypted backup")?
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .context("could not decrypt the backup; it was made with a different AUTOMATA_PASSWORD")?;
    Ok(Box::new(reader))
}

/// Set the password for tests, which share one process.
#[cfg(test)]
pub fn test_passphrase() {
    let _ = PASSPHRASE.set(Some("a long passphrase for tests".to_string().into()));
}

pub fn read_encrypted(value: &str, require_secret: bool) -> Result<Option<String>> {
    let encoded: String = value.split_whitespace().collect();
    ensure!(is_encrypted(&encoded), "expected a value from `automata encrypt`");
    let bytes = STANDARD.decode(&encoded).context("the encrypted value is incomplete")?;
    let file = age::Decryptor::new(bytes.as_slice()).context("the encrypted value is damaged")?;
    if !require_secret {
        return Ok(None);
    }
    // Held while decrypting, so concurrent config loads never multiply the memory cost.
    let mut cache = DECRYPTED.lock().unwrap();
    if let Some(secret) = cache.get(&encoded) {
        return Ok(Some(secret.clone()));
    }
    let secret = if file.is_scrypt() { decrypt(file, passphrase()?.clone())? } else { decrypt_with_keys(file)? };
    if cache.len() >= CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(encoded, secret.clone());
    Ok(Some(secret))
}

fn decrypt(file: age::Decryptor<&[u8]>, passphrase: SecretString) -> Result<String> {
    let mut identity = scrypt::Identity::new(passphrase);
    identity.set_max_work_factor(MAX_WORK_FACTOR);
    let reader = file
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .context("could not decrypt with AUTOMATA_PASSWORD")?;
    read_secret(reader)
}

fn decrypt_with_keys(file: age::Decryptor<&[u8]>) -> Result<String> {
    let keys = KEYS.lock().unwrap();
    let reader = file
        .decrypt(keys.values().map(|(identity, _)| identity as &dyn age::Identity))
        .context("could not decrypt with the encryption_key in the root automata.yml")?;
    read_secret(reader)
}

fn read_secret(mut reader: impl Read) -> Result<String> {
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

/// How the base64 of an age file for one kind of recipient starts.
fn header(kind: &str) -> String {
    // Whole 3-byte groups, so their base64 does not depend on what follows. Both kinds are six
    // letters long.
    STANDARD.encode(&format!("age-encryption.org/v1\n-> {kind} ").as_bytes()[..30])
}

/// Whether a setting is a value from `encrypt`: an age file in base64.
pub fn is_encrypted(value: &str) -> bool {
    let start: String = value.split_whitespace().collect::<String>().chars().take(40).collect();
    start == header("scrypt") || start == header("X25519")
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

/// Rewrite encrypted values under an infra folder: for its `encryption_key` when it has one, and
/// otherwise with the cheaper cost.
pub fn reencrypt(root: &Path) -> Result<usize> {
    let passphrase = passphrase()?;
    let mut files: Vec<PathBuf> = vec![root.join("automata.yml")];
    ensure!(files[0].is_file(), "{} has no automata.yml", root.display());
    let key = repo_key(root)?;
    ensure!(
        key.is_some() || strong(passphrase),
        "{PASSPHRASE_ENV} is under {STRONG_LENGTH} characters, so values keep the higher cost. \
         Choose a longer passphrase first."
    );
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
        let values = yaml
            .get("env")
            .and_then(|v| v.as_mapping())
            .into_iter()
            .flat_map(|values| values.values().filter_map(|v| v.as_str()))
            .filter(|value| is_encrypted(value));
        let mut changed = false;
        for value in values {
            let old: String = value.split_whitespace().collect();
            let done = match (work_factor(&old), &key) {
                (None, _) => true,
                (Some(_), Some(_)) => false,
                (Some(factor), None) => factor <= STRONG_WORK_FACTOR,
            };
            if done {
                continue;
            }
            let secret = read_encrypted(&old, true).with_context(|| file.display().to_string())?;
            let secret = secret.context("secret was not decrypted")?;
            let new = match &key {
                Some(public) => encrypt_for(public, &secret)?,
                None => encrypt_with(&secret, passphrase.clone(), STRONG_WORK_FACTOR)?,
            };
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
        let file = || age::Decryptor::new(encoded.as_slice()).unwrap();
        assert!(decrypt(file(), "wrong passphrase".to_string().into()).is_err());
        assert_eq!(decrypt(file(), password).unwrap(), plaintext);
        assert!(read_encrypted("bad ciphertext", false).is_err());
    }

    #[test]
    fn a_public_key_encrypts_without_the_password() {
        test_passphrase();
        let (public, private) = generate_key().unwrap();
        let ciphertext = encrypt_for(&public, "hunter2").unwrap();
        assert!(is_encrypted(&ciphertext) && work_factor(&ciphertext).is_none());
        assert_eq!(read_encrypted(&ciphertext, false).unwrap(), None);
        assert!(read_encrypted(&ciphertext, true).is_err(), "the key is not unlocked yet");
        unlock(&public, &private, false).unwrap();
        assert!(read_encrypted(&ciphertext, true).is_err());
        let (other, _) = generate_key().unwrap();
        assert!(unlock(&other, &private, true).is_err(), "the halves must match");
        assert!(unlock("age1nonsense", &private, false).is_err());
        unlock(&public, &private, true).unwrap();
        assert_eq!(read_encrypted(&ciphertext, true).unwrap().as_deref(), Some("hunter2"));

        let root = std::env::temp_dir().join(format!("automata-key-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("apps/web")).unwrap();
        let old = encrypt("moved").unwrap();
        std::fs::write(
            root.join("automata.yml"),
            format!("encryption_key:\n  public: {public}\n  private: {private}\n"),
        )
        .unwrap();
        std::fs::write(root.join("apps/web/automata.yml"), format!("env:\n  A: {old}\n")).unwrap();
        assert_eq!(repo_key(&root.join("apps/web")).unwrap().as_deref(), Some(public.as_str()));
        assert_eq!(reencrypt(&root).unwrap(), 1);
        assert_eq!(reencrypt(&root).unwrap(), 0);
        let text = std::fs::read_to_string(root.join("apps/web/automata.yml")).unwrap();
        let moved = text.trim_start_matches("env:\n  A: ").trim();
        assert_eq!(read_encrypted(moved, true).unwrap().as_deref(), Some("moved"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn backups_round_trip_and_older_plain_ones_still_open() {
        test_passphrase();
        let path = std::env::temp_dir().join(format!("automata-stream-test-{}", std::process::id()));
        let data = vec![7u8; 200_000];
        let mut writer = encrypt_stream(std::fs::File::create(&path).unwrap()).unwrap();
        writer.write_all(&data).unwrap();
        writer.finish().unwrap();
        let read = |path: &Path| -> Result<Vec<u8>> {
            let mut out = Vec::new();
            decrypt_stream(std::fs::File::open(path)?)?.read_to_end(&mut out)?;
            Ok(out)
        };
        assert_eq!(read(&path).unwrap(), data);
        let encrypted = std::fs::read(&path).unwrap();
        std::fs::write(&path, &encrypted[..encrypted.len() - 100]).unwrap();
        assert!(read(&path).is_err(), "a truncated backup is not restored");
        std::fs::write(&path, &data).unwrap();
        assert_eq!(read(&path).unwrap(), data);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reencryption_reads_the_cost_and_replaces_folded_values() {
        let password = SecretString::from("a test passphrase".to_string());
        let ciphertext = encrypt_with("x", password, 4).unwrap();
        assert_eq!(work_factor(&ciphertext), Some(4));
        assert!(is_encrypted(&ciphertext) && !is_encrypted("plain value"));
        let text = "env:\n  A: >-\n    abc\n    def\n  B: abz\n";
        assert_eq!(replace_folded(text, "abcdef", "NEW").unwrap(), "env:\n  A: >-\n    NEW\n  B: abz\n");
        assert!(replace_folded(text, "missing", "NEW").is_none());
    }
}
