//! iapcat — test/utility binary for the IAP tunnel.
//!
//!   iapcat --instance VM [--project P] [--zone Z] [--port 22] [--account A]
//!          Pipe stdin/stdout through the tunnel (usable as ssh ProxyCommand).
//!   iapcat --instance VM --listen 127.0.0.1:2222
//!          Local forward, like `gcloud compute start-iap-tunnel`.
//!   iapcat --print-token [--account A]
//!   iapcat --accounts

use anyhow::{anyhow, Result};
use iap::{TokenProvider, Target};
use std::sync::Arc;

#[derive(Default)]
struct Args {
    project: Option<String>,
    zone: Option<String>,
    instance: Option<String>,
    port: u16,
    account: Option<String>,
    listen: Option<String>,
    print_token: bool,
    accounts: bool,
}

fn parse() -> Result<Args> {
    let mut a = Args { port: 22, ..Default::default() };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or_else(|| anyhow!("{k} needs a value"));
        match k.as_str() {
            "--project" => a.project = Some(val()?),
            "--zone" => a.zone = Some(val()?),
            "--instance" => a.instance = Some(val()?),
            "--port" => a.port = val()?.parse()?,
            "--account" => a.account = Some(val()?),
            "--listen" => a.listen = Some(val()?),
            "--print-token" => a.print_token = true,
            "--accounts" => a.accounts = true,
            "-h" | "--help" => {
                eprintln!("usage: iapcat --instance VM [--project P] [--zone Z] [--port 22] [--account A] [--listen ADDR]\n       iapcat --print-token [--account A]\n       iapcat --accounts");
                std::process::exit(0);
            }
            other => return Err(anyhow!("unknown argument {other}")),
        }
    }
    Ok(a)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("IAP_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let args = parse()?;

    if args.accounts {
        let cfg = iap::read_gcloud_config();
        for acc in iap::list_accounts() {
            let mark = if cfg.account.as_deref() == Some(&acc) { "*" } else { " " };
            println!("{mark} {acc}");
        }
        return Ok(());
    }

    let tokens = Arc::new(TokenProvider::new(args.account.clone(), None)?);
    tracing::info!("account {:?} via {}", tokens.account(), tokens.source_description());

    if args.print_token {
        println!("{}", tokens.token().await?);
        return Ok(());
    }

    let cfg = iap::read_gcloud_config();
    let project = args.project.or(cfg.project).ok_or_else(|| anyhow!("--project required (no gcloud default)"))?;
    let zone = args.zone.or(cfg.zone).ok_or_else(|| anyhow!("--zone required (no gcloud default)"))?;
    let instance = args.instance.ok_or_else(|| anyhow!("--instance required"))?;
    let target = Target::instance(&project, &zone, &instance, args.port);

    if let Some(l) = args.listen {
        return iap::serve_local(l.parse()?, target, tokens).await;
    }

    let tun = iap::connect(target, tokens).await?;
    let (mut tr, mut tw) = tokio::io::split(tun);
    let up = async {
        tokio::io::copy(&mut tokio::io::stdin(), &mut tw).await?;
        tokio::io::AsyncWriteExt::shutdown(&mut tw).await
    };
    let mut stdout = tokio::io::stdout();
    let down = async {
        tokio::io::copy(&mut tr, &mut stdout).await?;
        tokio::io::AsyncWriteExt::flush(&mut stdout).await
    };
    // stdin EOF only half-closes; keep draining the remote side until it closes.
    tokio::pin!(down);
    tokio::select! {
        r = up => { r?; (&mut down).await?; }
        r = &mut down => { r?; }
    }
    Ok(())
}
