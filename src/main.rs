mod scanner;
mod ui;

use std::{str::FromStr, time::Duration};

use anyhow::{Context, Result, bail};
use clap::Parser;
use zookeeper_client::Client;

use crate::{scanner::scan, ui::UiAction};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Explore ZooKeeper znode data usage in an ncdu-like TUI"
)]
struct Args {
    /// ZooKeeper connection string, including an optional chroot
    #[arg(short, long, default_value = "localhost:2181")]
    server: String,

    /// Root znode to scan
    #[arg(short, long, default_value = "/")]
    path: String,

    /// Authentication in SCHEME:CREDENTIALS form; may be repeated
    #[arg(long, value_name = "SCHEME:CREDENTIALS")]
    auth: Vec<Auth>,

    /// ZooKeeper session timeout in seconds
    #[arg(long, default_value_t = 10)]
    session_timeout: u64,

    /// Maximum number of concurrent ZooKeeper reads
    #[arg(short, long, default_value_t = 32)]
    concurrency: usize,
}

#[derive(Clone, Debug)]
struct Auth {
    scheme: String,
    credentials: Vec<u8>,
}

impl FromStr for Auth {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (scheme, credentials) = value
            .split_once(':')
            .ok_or_else(|| "expected SCHEME:CREDENTIALS".to_owned())?;
        if scheme.is_empty() || credentials.is_empty() {
            return Err("scheme and credentials must not be empty".to_owned());
        }
        Ok(Self {
            scheme: scheme.to_owned(),
            credentials: credentials.as_bytes().to_vec(),
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    validate_args(&args)?;

    let client = connect(&args).await?;
    loop {
        eprintln!("Scanning {} on {} ...", args.path, args.server);
        let tree = scan(&client, &args.path, args.concurrency)
            .await
            .with_context(|| format!("failed to scan {}", args.path))?;
        eprintln!(
            "Scanned {} znodes ({} unreadable).",
            tree.total_nodes, tree.unreadable_nodes
        );

        if ui::run(tree)? == UiAction::Quit {
            break;
        }
    }

    Ok(())
}

fn validate_args(args: &Args) -> Result<()> {
    if !args.path.starts_with('/') {
        bail!("path must be absolute: {}", args.path);
    }
    if args.path.len() > 1 && args.path.ends_with('/') {
        bail!("path must not end with '/': {}", args.path);
    }
    if args.concurrency == 0 {
        bail!("concurrency must be greater than zero");
    }
    if args.session_timeout == 0 {
        bail!("session timeout must be greater than zero");
    }
    Ok(())
}

async fn connect(args: &Args) -> Result<Client> {
    let mut connector = Client::connector()
        .with_session_timeout(Duration::from_secs(args.session_timeout))
        .with_readonly(true);
    for auth in &args.auth {
        connector = connector.with_auth(&auth.scheme, &auth.credentials);
    }
    connector
        .connect(&args.server)
        .await
        .with_context(|| format!("failed to connect to {}", args.server))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auth_with_colons_in_credentials() {
        let auth = Auth::from_str("digest:user:password").unwrap();
        assert_eq!(auth.scheme, "digest");
        assert_eq!(auth.credentials, b"user:password");
    }

    #[test]
    fn rejects_relative_path() {
        let args = Args {
            server: "localhost:2181".to_owned(),
            path: "services".to_owned(),
            auth: vec![],
            session_timeout: 10,
            concurrency: 32,
        };
        assert!(validate_args(&args).is_err());
    }
}
