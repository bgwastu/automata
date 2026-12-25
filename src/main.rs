mod access;
mod alerts;
mod backup;
mod check;
mod cli;
mod commits;
mod config;
mod ctx;
mod deploy;
mod diff;
mod docker;
mod git;
mod history;
mod images;
mod jobs;
mod jobs_api;
mod monitor;
mod operations;
mod reconcile;
mod registry;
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
        Some("encrypt") if args.len() <= 2 => {
            cli::encrypt(std::path::Path::new(args.get(1).map_or(".", String::as_str)))
        }
        Some("keygen") if args.len() == 1 => cli::keygen(),
        Some("diff") if args.len() == 3 => diff::run(&args[1], &args[2]).await,
        Some("reencrypt") if args.len() <= 2 => {
            let dir = args.get(1).map_or(".", String::as_str);
            let count = secrets::reencrypt(std::path::Path::new(dir))?;
            println!("rewrote {count} encrypted value{}", if count == 1 { "" } else { "s" });
            Ok(())
        }
        Some("init") if args.len() == 2 => cli::init(std::path::Path::new(&args[1])),
        Some("check") => {
            let mut target = None;
            let mut deploy = false;
            for arg in &args[1..] {
                if arg == "--deploy" {
                    deploy = true;
                } else if arg == "--help" || arg == "-h" {
                    println!("usage: automata check [infra-dir | owner/repo[#branch]] [--deploy]");
                    return Ok(());
                } else if arg.starts_with('-') || target.replace(arg.clone()).is_some() {
                    bail!("usage: automata check [infra-dir | owner/repo[#branch]] [--deploy]");
                }
            }
            check::run(target.as_deref().unwrap_or("."), deploy).await
        }
        Some("schema") => {
            let kind = args.get(1).context("usage: automata schema root|app")?;
            println!("{}", serde_json::to_string_pretty(&config::schema(kind)?)?);
            Ok(())
        }
        Some(command @ ("init" | "encrypt" | "keygen" | "reencrypt" | "diff")) => {
            bail!("wrong arguments for {command}\n\n{}", cli::USAGE)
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
    secrets::load_keys(&ctx.env.data);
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
    tokio::spawn(reconcile::watch_commits(ctx.clone()));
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
