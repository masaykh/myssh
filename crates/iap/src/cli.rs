//! `myssh iap …` — command-line IAP tunnel tool (formerly iapcat).
//!
//!   myssh iap --instance VM [--project P] [--zone Z] [--port 22] [--account A]
//!          Pipe stdin/stdout through the tunnel (usable as ssh ProxyCommand).
//!   myssh iap --instance VM --listen 127.0.0.1:2222
//!          Local forward, like `gcloud compute start-iap-tunnel`.
//!   myssh iap --print-token [--account A]
//!   myssh iap --accounts
//!   myssh iap --list-projects | --list-instances [--project P]
//!   myssh iap --register-key --instance VM [--project P] [--zone Z] [--key PATH] [--user NAME] [--dry-run]
//!          Authorize a key for the VM like `gcloud compute ssh` (OS Login or ssh-keys metadata).

use anyhow::{anyhow, Result};
use crate::{TokenProvider, Target};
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
    list_instances: bool,
    list_projects: bool,
    register_key: bool,
    dry_run: bool,
    key: Option<String>,
    user: Option<String>,
}

fn parse(argv: Vec<String>) -> Result<Args> {
    let mut a = Args { port: 22, ..Default::default() };
    let mut it = argv.into_iter();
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
            "--list-instances" => a.list_instances = true,
            "--list-projects" => a.list_projects = true,
            "--register-key" => a.register_key = true,
            "--dry-run" => a.dry_run = true,
            "--key" => a.key = Some(val()?),
            "--user" => a.user = Some(val()?),
            "-h" | "--help" => {
                eprintln!("usage: myssh iap --instance VM [--project P] [--zone Z] [--port 22] [--account A] [--listen ADDR]\n       myssh iap --print-token [--account A]\n       myssh iap --list-projects | --list-instances [--project P]
       myssh iap --accounts\n       myssh iap --register-key --instance VM [--project P] [--zone Z] [--key PATH] [--user NAME] [--dry-run]");
                std::process::exit(0);
            }
            other => return Err(anyhow!("unknown argument {other}")),
        }
    }
    Ok(a)
}


/// Run with the arguments after `iap`. Logging must already be initialised by the caller.
pub async fn run(argv: Vec<String>) -> Result<()> {
    let args = parse(argv)?;

    if args.accounts {
        let cfg = crate::read_gcloud_config();
        for acc in crate::list_accounts() {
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
    if args.list_projects {
        for (id, name) in crate::gce::Gce::new(&tokens).list_projects().await? {
            println!("{id:40} {name}");
        }
        return Ok(());
    }
    if args.list_instances {
        let project = args.project.clone().or_else(|| crate::read_gcloud_config().project).ok_or_else(|| anyhow!("--project required"))?;
        for i in crate::gce::Gce::new(&tokens).list_instances(&project).await? {
            println!("{:30} {:16} {:12} {:16} {}", i.name, i.zone, i.status, i.internal_ip, i.machine_type);
        }
        return Ok(());
    }

    let cfg = crate::read_gcloud_config();
    let project = args.project.or(cfg.project).ok_or_else(|| anyhow!("--project required (no gcloud default)"))?;
    let zone = args.zone.or(cfg.zone).ok_or_else(|| anyhow!("--zone required (no gcloud default)"))?;
    let instance = args.instance.ok_or_else(|| anyhow!("--instance required"))?;
    if args.register_key {
        let key = args
            .key
            .map(std::path::PathBuf::from)
            .or_else(crate::gce::default_key_path)
            .ok_or_else(|| anyhow!("--key required"))?;
        let pubkey = crate::gce::read_public_key(&key)?;
        let gce = crate::gce::Gce::new(&tokens);
        let (method, _, _) = gce.detect(&project, &zone, &instance).await?;
        eprintln!("key:    {} ({})", key.display(), pubkey.split_whitespace().next().unwrap_or("?"));
        eprintln!("method: {method:?}");
        if args.dry_run {
            if method != crate::gce::Method::OsLogin {
                let acc = tokens.account().unwrap_or_default();
                eprintln!("user:   {}", args.user.unwrap_or_else(|| crate::gce::default_metadata_username(acc)));
            }
            eprintln!("dry run: nothing written");
            return Ok(());
        }
        let r = gce.register_key(&project, &zone, &instance, &pubkey, args.user.as_deref()).await?;
        let state = if r.changed { "registered" } else { "already present" };
        println!("{state} via {:?}; log in as: {}", r.method, r.username);
        return Ok(());
    }

    let target = Target::instance(&project, &zone, &instance, args.port);

    if let Some(l) = args.listen {
        return crate::serve_local(l.parse()?, target, tokens).await;
    }

    let tun = crate::connect(target, tokens).await?;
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
