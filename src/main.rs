mod access;
mod alerts;
mod backup;
mod cli;
mod commits;
mod config;
mod ctx;
mod deploy;
mod docker;
mod git;
mod history;
mod images;
mod jobs;
mod jobs_api;
mod monitor;
mod operations;
mod reconcile;
mod sched;
mod secrets;
mod selfupdate;
mod server;
mod session;
mod tunnel;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => serve().await,
        Some("--version" | "-V") => {
            println!("automata {}", selfupdate::VERSION);
            Ok(())
        }
        Some("help" | "--help" | "-h") => {
            println!("{}", cli::USAGE);
            Ok(())
        }
        Some("update") => update().await,
        Some("encrypt") => {
            if args.len() > 1 {
                bail!("usage: automata encrypt < secret-file");
            }
            let mut value = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut value)?;
            println!("{}", secrets::encrypt(&value)?);
            Ok(())
        }
        Some("reencrypt") if args.len() <= 2 => {
            let dir = args.get(1).map_or(".", String::as_str);
            let count = secrets::reencrypt(std::path::Path::new(dir))?;
            println!("rewrote {count} encrypted value{}", if count == 1 { "" } else { "s" });
            Ok(())
        }
        Some("init") if args.len() == 2 => cli::init(std::path::Path::new(&args[1])),
        Some("check") => {
            let mut dir = None;
            let mut require_secrets = false;
            let mut deploy = false;
            for arg in &args[1..] {
                if arg == "--require-secrets" {
                    require_secrets = true;
                } else if arg == "--deploy" {
                    deploy = true;
                } else if arg.starts_with('-') || dir.replace(arg).is_some() {
                    bail!("usage: automata check [infra-dir] [--require-secrets | --deploy]");
                }
            }
            check(dir.map_or(".", String::as_str), require_secrets || deploy, deploy).await
        }
        Some("schema") => {
            let kind = args.get(1).context("usage: automata schema root|app")?;
            println!("{}", serde_json::to_string_pretty(&config::schema(kind)?)?);
            Ok(())
        }
        Some(_) => cli::operate(&args).await,
    }
}

async fn serve() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .without_time()
        .init();
    // Before anything that could fail, so a broken release is always counted.
    let data = cli::data_dir();
    if let Some(previous) = selfupdate::guard(&data, selfupdate::VERSION) {
        selfupdate::restart(&previous);
    }
    let ctx = ctx::Ctx::new(config::Env::load()?)?;
    session::init(&ctx.env.data)?;
    ctx.operations.recover_operator_operations()?;

    // Docker may still be starting at boot.
    let gateway = loop {
        match docker::ensure_network(reconcile::NETWORK).await {
            Ok(g) => break g,
            Err(e) => {
                tracing::warn!("waiting for docker: {e:#}");
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    };

    // Loopback for the host itself, the network gateway for cloudflared.
    let app = server::router(ctx.clone());
    for ip in ["127.0.0.1", gateway.as_str()] {
        let addr = format!("{ip}:{}", ctx.env.port);
        let listener = match tokio::net::TcpListener::bind(&addr).await {
            Ok(l) => l,
            Err(e) if ip != "127.0.0.1" => {
                tracing::warn!("cannot listen on {addr}, the dashboard domain will not work: {e}");
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("listening on {addr}")),
        };
        tracing::info!("dashboard on http://{addr}");
        let app = app.clone();
        tokio::spawn(async move { axum::serve(listener, app).await });
    }

    // A backup that was cut off mid-copy may have left containers paused.
    docker::unpause_all().await;
    jobs::recover(&ctx).await?;
    backup::recover(&ctx).await;
    history::recover(&ctx).await;
    let socket = ctx.data().join("operator.sock");
    let listener =
        server::operator_listener(&socket).await.with_context(|| format!("listening on {}", socket.display()))?;
    let operator = server::operator_router(ctx.clone());
    tokio::spawn(async move { axum::serve(listener, operator).await });
    tokio::spawn(jobs::run(ctx.clone()));
    tokio::spawn(sched::run(ctx.clone()));
    tokio::spawn(commits::run(ctx.clone()));
    tokio::spawn(monitor::run(ctx.clone()));
    tokio::spawn(alerts::run(ctx.clone()));
    tokio::spawn(reconcile::watch_docker(ctx.clone()));
    let check = ctx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(90)).await;
        selfupdate::confirm(check.data());
        selfupdate::run(&check).await;
    });
    tracing::info!("automata {} watching {}", selfupdate::VERSION, ctx.env.infra);
    reconcile::run(ctx).await;
    Ok(())
}

/// Read an infra checkout the way the service would and report what it found.
async fn check(dir: &str, require_secrets: bool, deploy: bool) -> Result<()> {
    let config = config::load_checked(std::path::Path::new(dir), require_secrets)?;
    if !require_secrets {
        println!("Checking configuration only. Use --deploy in the service environment to verify secrets and Compose.");
    }
    println!(
        "dashboard: {} (auth: {:?})",
        config.dashboard.domain.as_deref().unwrap_or("local only"),
        config.dashboard.auth
    );
    let scratch = deploy.then(Preflight::new).transpose()?;
    let mut failures = config.invalid.len();
    for app in &config.apps {
        if let Some(scratch) = &scratch {
            let result = async {
                let target = reconcile::target(&scratch.ctx, app, None).await?;
                deploy::prepare(&scratch.ctx, app, &target, &scratch.ctx.builds(&app.name).join("check")).await?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = result {
                println!("FAIL {}: {error:#}", app.name);
                failures += 1;
                continue;
            }
        }
        let urls: Vec<_> = app.domains.iter().map(|d| d.host.as_str()).collect();
        let backup =
            app.backup.as_ref().map(|b| format!(", backup {:?} at {}", b.mode, b.schedule)).unwrap_or_default();
        println!("ok   {}: {}{backup}", app.name, if urls.is_empty() { "no domains".into() } else { urls.join(", ") });
    }
    for (name, e) in &config.invalid {
        println!("FAIL {name}: {e}");
    }
    if failures != 0 {
        bail!("{failures} app(s) have errors");
    }
    Ok(())
}

/// Private scratch state for the same Compose validation used during deployment.
struct Preflight {
    dir: std::path::PathBuf,
    ctx: std::sync::Arc<ctx::Ctx>,
}

impl Preflight {
    fn new() -> Result<Self> {
        use ring::rand::SecureRandom;
        use std::os::unix::fs::DirBuilderExt;
        let mut suffix = [0u8; 12];
        ring::rand::SystemRandom::new()
            .fill(&mut suffix)
            .map_err(|_| anyhow::anyhow!("cannot allocate preflight directory"))?;
        let dir = std::env::temp_dir().join(format!("automata-check-{}", hex::encode(suffix)));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let env = config::Env {
            data: dir.clone(),
            infra: String::new(),
            github_token: std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()),
            port: 0,
            release_repo: String::new(),
        };
        match ctx::Ctx::new(env) {
            Ok(ctx) => Ok(Self { dir, ctx }),
            Err(error) => {
                let _ = std::fs::remove_dir_all(dir);
                Err(error)
            }
        }
    }
}

impl Drop for Preflight {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn update() -> Result<()> {
    let http = reqwest::Client::builder().user_agent(concat!("automata/", env!("CARGO_PKG_VERSION"))).build()?;
    let repo = std::env::var("RELEASE_REPO").unwrap_or_else(|_| "bgwastu/automata".into());
    let token = std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty());
    let Some(update) = selfupdate::check(&http, &repo, token.as_deref()).await? else {
        println!("automata {} is the latest", selfupdate::VERSION);
        return Ok(());
    };
    let exe = selfupdate::install(&http, &update, &cli::data_dir()).await?;
    println!("installed automata {} at {}; restart the service to use it", update.version, exe.display());
    Ok(())
}
