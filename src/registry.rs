//! Asking a registry which image a tag points to, without Docker and without downloading it.
//! Registries do not count this against their pull limits.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::header::{ACCEPT, AUTHORIZATION, WWW_AUTHENTICATE};
use reqwest::{Method, StatusCode};
use serde::Deserialize;

const TIMEOUT: Duration = Duration::from_secs(15);
const MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// Sign-in tokens by registry and repository, until they expire.
static TOKENS: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

#[derive(Debug, PartialEq)]
struct Reference {
    /// As Docker names it in its own config.
    registry: String,
    repository: String,
    tag: String,
}

impl Reference {
    fn parse(image: &str) -> Self {
        let (first, rest) = image.split_once('/').unwrap_or(("", image));
        // Docker's own rule for telling a registry from a Docker Hub account.
        let (registry, path) = match first.contains(['.', ':']) || first == "localhost" {
            true => (first, rest),
            false => ("docker.io", image),
        };
        let (repository, tag) = match path.rsplit_once(':') {
            Some((repository, tag)) => (repository, tag),
            None => (path, "latest"),
        };
        let official = registry == "docker.io" && !repository.contains('/');
        let repository = if official { format!("library/{repository}") } else { repository.into() };
        Self { registry: registry.into(), repository, tag: tag.into() }
    }

    fn url(&self) -> String {
        let host = if self.registry == "docker.io" { "registry-1.docker.io" } else { &self.registry };
        // The same exception as Docker makes for a registry on this machine.
        let local = host == "localhost" || host.starts_with("localhost:") || host.starts_with("127.");
        let scheme = if local { "http" } else { "https" };
        format!("{scheme}://{host}/v2/{}/manifests/{}", self.repository, self.tag)
    }
}

/// The digest `image`'s tag points to now.
pub async fn digest(http: &reqwest::Client, image: &str) -> Result<String> {
    let reference = Reference::parse(image);
    let key = format!("{}/{}", reference.registry, reference.repository);
    let known = TOKENS.lock().unwrap().get_or_insert_default().get(&key).cloned();
    let known = known.filter(|(_, until)| *until > Instant::now()).map(|(token, _)| token);
    let ask = |token: Option<String>| {
        let mut request = http.request(Method::HEAD, reference.url()).header(ACCEPT, MANIFESTS).timeout(TIMEOUT);
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, token);
        }
        request.send()
    };
    let mut response = ask(known).await.with_context(|| format!("asking for {image}"))?;
    if response.status() == StatusCode::UNAUTHORIZED {
        let challenge = response.headers().get(WWW_AUTHENTICATE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let (token, lifetime) =
            sign_in(http, &reference, challenge).await.with_context(|| format!("signing in for {image}"))?;
        TOKENS.lock().unwrap().get_or_insert_default().insert(key, (token.clone(), Instant::now() + lifetime));
        response = ask(Some(token)).await.with_context(|| format!("asking for {image}"))?;
    }
    if !response.status().is_success() {
        bail!("the registry answered HTTP {} for {image}", response.status().as_u16());
    }
    let digest = response.headers().get("docker-content-digest").and_then(|v| v.to_str().ok());
    digest.map(str::to_string).with_context(|| format!("the registry gave no digest for {image}"))
}

/// Answer a registry's challenge, with the login Docker has for it if there is one.
async fn sign_in(http: &reqwest::Client, reference: &Reference, challenge: &str) -> Result<(String, Duration)> {
    #[derive(Deserialize)]
    struct Token {
        token: Option<String>,
        access_token: Option<String>,
        expires_in: Option<u64>,
    }
    let login = docker_login(&reference.registry).map(|login| format!("Basic {login}"));
    let Some(parameters) = challenge.strip_prefix("Bearer ") else {
        return Ok((login.context("the registry needs a docker login")?, Duration::from_secs(300)));
    };
    let parameter = |name: &str| {
        parameters.split(',').find_map(|p| p.trim().strip_prefix(name)?.strip_prefix("=\"")?.strip_suffix('"'))
    };
    let realm = parameter("realm").context("the registry did not say where to sign in")?;
    anyhow::ensure!(realm.starts_with("https://"), "the registry asks to sign in without TLS");
    let scope = format!("repository:{}:pull", reference.repository);
    let mut query = vec![("scope", scope.as_str())];
    query.extend(parameter("service").map(|service| ("service", service)));
    let mut request = http.get(realm).query(&query).timeout(TIMEOUT);
    if let Some(login) = login {
        request = request.header(AUTHORIZATION, login);
    }
    let token: Token = request.send().await?.error_for_status()?.json().await?;
    let lifetime = Duration::from_secs(token.expires_in.unwrap_or(60).saturating_sub(10));
    Ok((format!("Bearer {}", token.token.or(token.access_token).context("no token in the answer")?), lifetime))
}

/// The login `docker login` saved in its config file, as base64 of `user:password`.
fn docker_login(registry: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(default)]
        auths: HashMap<String, Login>,
    }
    #[derive(Deserialize)]
    struct Login {
        auth: Option<String>,
    }
    let folder = std::env::var_os("DOCKER_CONFIG").map(std::path::PathBuf::from).or_else(|| {
        Some(std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or("/root".into())).join(".docker"))
    })?;
    let mut config: Config = serde_json::from_slice(&std::fs::read(folder.join("config.json")).ok()?).ok()?;
    let name = if registry == "docker.io" { "https://index.docker.io/v1/" } else { registry };
    config.auths.remove(name)?.auth.filter(|auth| !auth.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_read_as_docker_reads_them() {
        for (image, url) in [
            ("nginx", "https://registry-1.docker.io/v2/library/nginx/manifests/latest"),
            ("neosmemo/memos:stable", "https://registry-1.docker.io/v2/neosmemo/memos/manifests/stable"),
            ("ghcr.io/a/b/c:main", "https://ghcr.io/v2/a/b/c/manifests/main"),
            ("localhost:5000/app", "http://localhost:5000/v2/app/manifests/latest"),
        ] {
            assert_eq!(Reference::parse(image).url(), url);
        }
    }

    #[tokio::test]
    async fn a_digest_is_read_after_signing_in_once() {
        use axum::http::HeaderMap;
        use axum::response::IntoResponse;
        // Signing in needs TLS, so this registry takes a token that is already known.
        let app = axum::Router::new().fallback(|method: Method, headers: HeaderMap| async move {
            assert_eq!(method, Method::HEAD);
            match headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
                Some("Bearer good") => [("docker-content-digest", "sha256:abc")].into_response(),
                _ => {
                    let challenge = r#"Bearer realm="http://127.0.0.1/token",service="s""#;
                    (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, challenge)]).into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let image = format!("{host}/me/app:main");
        let error = format!("{:#}", digest(&http, &image).await.unwrap_err());
        assert!(error.contains("without TLS"), "{error}");
        let until = Instant::now() + TIMEOUT;
        TOKENS.lock().unwrap().get_or_insert_default().insert(format!("{host}/me/app"), ("Bearer good".into(), until));
        assert_eq!(digest(&http, &image).await.unwrap(), "sha256:abc");
        server.abort();
    }
}
