//! Replacing the running binary with the newest GitHub release.
//!
//! A release is only installed when its binary carries an Ed25519 signature from the key below,
//! made by the release workflow. A checksum alone would not help: whoever can replace the binary
//! on GitHub can replace its checksum too.
//!
//! The replaced binary is kept. A new version that cannot stay up through a few starts is swapped
//! back out and not installed again.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ctx::Ctx;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The release signing key, raw and base64. Its private half is the RELEASE_SIGNING_KEY secret.
pub const PUBLIC_KEY: &str = "saRr21Cxnmgmn8fd9RFmjMGZA9nuCiGN71v3XJVswjw=";
/// Written while a new version proves itself.
const MARKER: &str = "update.json";
const REJECTED: &str = "rejected-version";
const MAX_STARTS: u32 = 3;

#[derive(Serialize, Deserialize)]
struct Marker {
    version: String,
    exe: PathBuf,
    previous: PathBuf,
    starts: u32,
}

/// Count a start of a just-installed version. After too many, put the previous binary back and
/// return it for the caller to run.
pub fn guard(data: &Path, version: &str) -> Option<PathBuf> {
    let path = data.join(MARKER);
    let marker: Option<Marker> = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let mut marker = marker.filter(|m| m.version == version)?;
    marker.starts += 1;
    if marker.starts <= MAX_STARTS {
        if let Err(error) = write_marker(data, &marker) {
            tracing::error!("recording the update check: {error:#}");
        }
        return None;
    }
    tracing::error!("automata {version} failed to stay up {MAX_STARTS} times; going back to the previous version");
    let restored = std::fs::write(data.join(REJECTED), version)
        .and_then(|()| std::fs::rename(&marker.previous, &marker.exe))
        .and_then(|()| std::fs::remove_file(&path));
    match restored {
        Ok(()) => Some(marker.exe),
        Err(error) => {
            tracing::error!("restoring the previous version: {error}");
            None
        }
    }
}

/// The running version stayed up, so there is nothing to go back from.
pub fn confirm(data: &Path) {
    let _ = std::fs::remove_file(data.join(MARKER));
}

fn write_marker(data: &Path, marker: &Marker) -> Result<()> {
    std::fs::create_dir_all(data)?;
    std::fs::write(data.join(MARKER), serde_json::to_vec(marker)?)?;
    Ok(())
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
pub struct Update {
    pub version: semver::Version,
    binary: String,
    checksum: String,
    signature: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReleaseCache {
    repo: String,
    etag: Option<String>,
    update: Option<Update>,
}

/// The newest release, if it is newer than this binary and has a build for this machine.
pub async fn check(http: &reqwest::Client, repo: &str, token: Option<&str>) -> Result<Option<Update>> {
    let mut cache = ReleaseCache::default();
    check_cached(http, repo, token, &mut cache).await
}

/// Same as `check`, reusing an `ETag` so `304 Not Modified` responses do not burn rate limit.
pub async fn check_cached(
    http: &reqwest::Client,
    repo: &str,
    token: Option<&str>,
    cache: &mut ReleaseCache,
) -> Result<Option<Update>> {
    if cache.repo != repo {
        *cache = ReleaseCache { repo: repo.to_string(), etag: None, update: None };
    }
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    check_url(http, &url, token, cache).await
}

async fn check_url(
    http: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    cache: &mut ReleaseCache,
) -> Result<Option<Update>> {
    let mut req = http.get(url).timeout(Duration::from_secs(20));
    // Signed-in requests get a much higher rate limit.
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(etag) = &cache.etag {
        req = req.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let res = req.send().await?;
    if res.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(cache.update.clone());
    }
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        cache.etag = None;
        cache.update = None;
        return Ok(None);
    }
    let res = res.error_for_status()?;
    let etag = res.headers().get(reqwest::header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
    let release: Release = res.json().await?;
    let update = parse_release(release)?;
    cache.etag = etag;
    cache.update = update.clone();
    Ok(update)
}

fn parse_release(release: Release) -> Result<Option<Update>> {
    let version =
        semver::Version::parse(release.tag_name.trim_start_matches('v')).context("release tag is not a version")?;
    if version <= semver::Version::parse(VERSION)? {
        return Ok(None);
    }
    let name = format!("automata-{}-linux", std::env::consts::ARCH);
    let url = |n: &str| release.assets.iter().find(|a| a.name == n).map(|a| a.browser_download_url.clone());
    let (Some(binary), Some(checksum)) = (url(&name), url(&format!("{name}.sha256"))) else {
        bail!("release {version} has no {name}");
    };
    let signature = url(&format!("{name}.sig")).with_context(|| format!("release {version} is not signed"))?;
    Ok(Some(Update { version, binary, checksum, signature }))
}

/// Download, verify and swap in the new binary. Returns its path.
pub async fn install(http: &reqwest::Client, update: &Update, data: &Path) -> Result<PathBuf> {
    let get = |url: String| async move {
        let res = http.get(url).timeout(Duration::from_secs(300)).send().await?.error_for_status()?;
        anyhow::Ok(res.bytes().await?)
    };
    let sum = String::from_utf8(get(update.checksum.clone()).await?.to_vec())?;
    let want = sum.split_whitespace().next().context("empty checksum file")?.to_lowercase();
    let bytes = get(update.binary.clone()).await?;
    if hex::encode(Sha256::digest(&bytes)) != want {
        bail!("checksum mismatch for {}", update.binary);
    }
    let sig = get(update.signature.clone()).await?;
    let key = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PUBLIC_KEY)?;
    verify(&key, &bytes, &sig).with_context(|| format!("release {}", update.version))?;

    let exe = std::env::current_exe()?.canonicalize()?;
    let tmp = exe.with_file_name(".automata.new");
    tokio::fs::write(&tmp, &bytes).await?;
    tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).await?;
    let out = tokio::process::Command::new(&tmp).arg("--version").output().await;
    let runs = out
        .as_ref()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(&update.version.to_string()));
    if !runs {
        let _ = tokio::fs::remove_file(&tmp).await;
        bail!("the new binary does not run on this machine");
    }
    let previous = exe.with_file_name(".automata.previous");
    tokio::fs::copy(&exe, &previous).await.context("keeping the current binary")?;
    let marker = Marker { version: update.version.to_string(), exe: exe.clone(), previous, starts: 0 };
    if let Err(error) = write_marker(data, &marker) {
        tracing::warn!("cannot record the update, so it will not be rolled back automatically: {error:#}");
    }
    tokio::fs::rename(&tmp, &exe).await?;
    Ok(exe)
}

/// The scheduled check. Installs the update between tasks and restarts in place.
pub async fn run(ctx: &Ctx) {
    let Ok(_only) = ctx.self_update_check.try_lock() else { return };
    let mut cache = ctx.self_status.lock().unwrap().release_cache.clone();
    let found = check_cached(&ctx.http, &ctx.env.release_repo, ctx.env.github_token.as_deref(), &mut cache).await;
    let rejected = std::fs::read_to_string(ctx.data().join(REJECTED)).unwrap_or_default();
    let update = {
        let mut s = ctx.self_status.lock().unwrap();
        match found {
            Ok(u) => {
                s.release_cache = cache;
                s.latest = u.as_ref().map(|u| u.version.to_string());
                s.install_failed = u.as_ref().is_some_and(|u| u.version.to_string() == rejected.trim());
                s.error = u
                    .as_ref()
                    .filter(|u| u.version.to_string() == rejected.trim())
                    .map(|u| format!("{} failed to start and was rolled back", u.version));
                u.filter(|u| u.version.to_string() != rejected.trim())
            }
            Err(e) => {
                s.error = Some(format!("{e:#}"));
                s.install_failed = false;
                None
            }
        }
    };
    ctx.changed();
    let on = ctx.config().is_none_or(|c| c.self_update);
    let Some(update) = update.filter(|_| on) else { return };

    let Ok(_slots) = ctx.job_slots.try_acquire_many(crate::jobs::MAX_CONCURRENT as u32) else { return };
    ctx.queue("automata", "self-update", async {
        tracing::info!("updating to {}", update.version);
        match install(&ctx.http, &update, ctx.data()).await {
            Ok(exe) => restart(&exe),
            Err(e) => {
                tracing::error!("self-update: {e:#}");
                let mut status = ctx.self_status.lock().unwrap();
                status.error = Some(format!("update to {}: {e:#}", update.version));
                status.install_failed = true;
            }
        }
    })
    .await;
}

fn verify(key: &[u8], bytes: &[u8], sig: &[u8]) -> Result<()> {
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(bytes, sig)
        .map_err(|_| anyhow::anyhow!("the signature does not match the release signing key"))
}

/// Replace this process with the new binary. Same pid, so systemd keeps tracking it.
pub fn restart(exe: &Path) {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(exe).args(std::env::args_os().skip(1)).exec();
    tracing::error!("restarting after update: {err}");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn signatures() {
        let rng = ring::rand::SystemRandom::new();
        let pair = Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
        let sig = pair.sign(b"binary");
        let key = pair.public_key().as_ref();
        assert!(super::verify(key, b"binary", sig.as_ref()).is_ok());
        assert!(super::verify(key, b"other", sig.as_ref()).is_err());
        let embedded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, super::PUBLIC_KEY).unwrap();
        assert_eq!(embedded.len(), 32);
        assert!(super::verify(&embedded, b"binary", sig.as_ref()).is_err());
    }

    #[test]
    fn a_version_that_keeps_dying_is_swapped_back() {
        let dir = std::env::temp_dir().join(format!("automata-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, previous) = (dir.join("automata"), dir.join("previous"));
        std::fs::write(&exe, "new").unwrap();
        std::fs::write(&previous, "old").unwrap();
        let marker = super::Marker { version: "9.0.0".into(), exe: exe.clone(), previous, starts: 0 };
        super::write_marker(&dir, &marker).unwrap();
        assert_eq!(super::guard(&dir, "8.0.0"), None, "another version is not counted");
        for _ in 0..super::MAX_STARTS {
            assert_eq!(super::guard(&dir, "9.0.0"), None);
        }
        assert_eq!(super::guard(&dir, "9.0.0"), Some(exe.clone()));
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(dir.join(super::REJECTED)).unwrap(), "9.0.0");
        assert_eq!(super::guard(&dir, "9.0.0"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_installer_verifies_with_the_same_key() {
        let raw = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, super::PUBLIC_KEY).unwrap();
        // An Ed25519 public key in DER is this fixed prefix followed by the key.
        let der = [hex::decode("302a300506032b6570032100").unwrap(), raw].concat();
        let pem = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, der);
        assert!(include_str!("../install.sh").contains(&pem), "install.sh needs {pem}");
    }

    #[tokio::test]
    async fn etag_304_reuses_cached_release() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use axum::Router;
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::IntoResponse;
        use axum::routing::get;

        let calls = Arc::new(AtomicUsize::new(0));
        let asset_prefix = format!("automata-{}-linux", std::env::consts::ARCH);
        let app = Router::new().route(
            "/releases/latest",
            get({
                let calls = calls.clone();
                let asset_prefix = asset_prefix.clone();
                move |headers: HeaderMap| {
                    let calls = calls.clone();
                    let asset_prefix = asset_prefix.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        let inm = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok());
                        if n == 0 {
                            assert_eq!(inm, None);
                            let body = serde_json::json!({
                                "tag_name": "v99.0.0",
                                "assets": [
                                    { "name": asset_prefix, "browser_download_url": "https://example.invalid/bin" },
                                    { "name": format!("{asset_prefix}.sha256"), "browser_download_url": "https://example.invalid/sha" },
                                    { "name": format!("{asset_prefix}.sig"), "browser_download_url": "https://example.invalid/sig" },
                                ]
                            });
                            ([(header::ETAG, "\"v99\"")], axum::Json(body)).into_response()
                        } else if n == 1 {
                            assert_eq!(inm, Some("\"v99\""));
                            StatusCode::NOT_MODIFIED.into_response()
                        } else {
                            assert_eq!(inm, Some("\"v99\""));
                            let body = serde_json::json!({
                                "tag_name": format!("v{}", super::VERSION),
                                "assets": []
                            });
                            ([(header::ETAG, "\"current\"")], axum::Json(body)).into_response()
                        }
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let http = reqwest::Client::new();
        let url = format!("http://{addr}/releases/latest");
        let mut cache = super::ReleaseCache::default();

        let first = super::check_url(&http, &url, None, &mut cache).await.unwrap().unwrap();
        assert_eq!(first.version, semver::Version::new(99, 0, 0));
        assert_eq!(cache.etag.as_deref(), Some("\"v99\""));

        let second = super::check_url(&http, &url, None, &mut cache).await.unwrap().unwrap();
        assert_eq!(second.version, semver::Version::new(99, 0, 0));

        let third = super::check_url(&http, &url, None, &mut cache).await.unwrap();
        assert!(third.is_none());
        assert_eq!(cache.etag.as_deref(), Some("\"current\""));
    }
}
