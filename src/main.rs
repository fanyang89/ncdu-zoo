mod jute;
mod leveldb;
mod model;
mod ui;
mod zookeeper;
mod zookeeper_db;

use std::{path::PathBuf, str::FromStr, time::Duration};

use anyhow::{Context, Result, bail};
use clap::{Args as ClapArgs, Parser, Subcommand};
use zookeeper_client::Client;

use crate::{
    leveldb::{DelimiterStrategy, FixedBytesStrategy, PrefixStrategy},
    ui::{UiAction, UiConfig},
    zookeeper::scan as scan_zookeeper,
};

const ZOOKEEPER_UI: UiConfig = UiConfig {
    title: "ncdu-kv: ZooKeeper",
    item_label: "znodes",
};
const LEVELDB_UI: UiConfig = UiConfig {
    title: "ncdu-kv: LevelDB",
    item_label: "entries",
};
const ZOOKEEPER_DB_UI: UiConfig = UiConfig {
    title: "ncdu-kv: ZooKeeper DB",
    item_label: "znodes",
};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Explore ZooKeeper and LevelDB prefix usage in an ncdu-like TUI"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Scan a ZooKeeper znode tree
    Zookeeper(ZookeeperArgs),
    /// Restore and scan an offline ZooKeeper server database
    ZookeeperDb(ZookeeperDbArgs),
    /// Scan an offline LevelDB database
    Leveldb(LeveldbArgs),
}

#[derive(Debug, ClapArgs)]
struct ZookeeperArgs {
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

#[derive(Debug, ClapArgs)]
struct LeveldbArgs {
    /// Existing offline LevelDB directory
    #[arg(long, value_name = "DIRECTORY")]
    db_path: PathBuf,

    /// Split LevelDB keys on this delimiter [default: /]
    #[arg(long, conflicts_with = "prefix_bytes")]
    delimiter: Option<String>,

    /// Split LevelDB keys into chunks of this many bytes
    #[arg(long, conflicts_with = "delimiter")]
    prefix_bytes: Option<usize>,

    /// Override the persisted comparator name while retaining bytewise behavior
    #[arg(long)]
    comparator_name: Option<String>,
}

#[derive(Debug, ClapArgs)]
struct ZookeeperDbArgs {
    /// Offline ZooKeeper dataDir containing version-2 snapshots
    #[arg(long, value_name = "DIRECTORY")]
    data_dir: PathBuf,

    /// Offline ZooKeeper dataLogDir; defaults to dataDir
    #[arg(long, value_name = "DIRECTORY")]
    data_log_dir: Option<PathBuf>,

    /// Root znode to display after restoring the database
    #[arg(short, long, default_value = "/")]
    path: String,

    /// Maximum Jute buffer or transaction size in bytes
    #[arg(long, default_value_t = zookeeper_db::DEFAULT_MAX_BUFFER_BYTES)]
    max_buffer_bytes: usize,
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
    match Cli::parse().command {
        Command::Zookeeper(args) => {
            validate_zookeeper_args(&args)?;
            run_zookeeper(&args).await
        }
        Command::ZookeeperDb(args) => {
            validate_zookeeper_db_args(&args)?;
            run_zookeeper_db(&args)
        }
        Command::Leveldb(args) => {
            validate_leveldb_args(&args)?;
            run_leveldb(&args)
        }
    }
}

fn run_zookeeper_db(args: &ZookeeperDbArgs) -> Result<()> {
    let data_log_dir = args.data_log_dir.as_deref().unwrap_or(&args.data_dir);
    loop {
        eprintln!(
            "Restoring offline ZooKeeper database from {} ...",
            args.data_dir.display()
        );
        let tree = zookeeper_db::scan(
            &args.data_dir,
            data_log_dir,
            &args.path,
            args.max_buffer_bytes,
        )
        .with_context(|| {
            format!(
                "failed to restore ZooKeeper database at {}",
                args.data_dir.display()
            )
        })?;
        eprintln!("Scanned {} znodes.", tree.total_items);

        if ui::run(tree, ZOOKEEPER_DB_UI)? == UiAction::Quit {
            break;
        }
    }
    Ok(())
}

async fn run_zookeeper(args: &ZookeeperArgs) -> Result<()> {
    let client = connect(args).await?;
    loop {
        eprintln!("Scanning {} on {} ...", args.path, args.server);
        let tree = scan_zookeeper(&client, &args.path, args.concurrency)
            .await
            .with_context(|| format!("failed to scan {}", args.path))?;
        eprintln!(
            "Scanned {} znodes ({} unreadable).",
            tree.total_items, tree.unreadable_items
        );

        if ui::run(tree, ZOOKEEPER_UI)? == UiAction::Quit {
            break;
        }
    }

    Ok(())
}

fn run_leveldb(args: &LeveldbArgs) -> Result<()> {
    let db_path = &args.db_path;
    let strategy: Box<dyn PrefixStrategy> = match args.prefix_bytes {
        Some(width) => Box::new(FixedBytesStrategy::new(width)?),
        None => Box::new(DelimiterStrategy::new(
            args.delimiter.as_deref().unwrap_or("/").as_bytes().to_vec(),
        )?),
    };
    let comparator_name = leveldb::comparator_name(args.comparator_name.as_deref())?;

    loop {
        eprintln!("Scanning offline LevelDB {} ...", db_path.display());
        let tree = leveldb::scan(db_path, strategy.as_ref(), comparator_name)
            .with_context(|| format!("failed to scan LevelDB {}", db_path.display()))?;
        eprintln!("Scanned {} LevelDB entries.", tree.total_items);

        if ui::run(tree, LEVELDB_UI)? == UiAction::Quit {
            break;
        }
    }

    Ok(())
}

fn validate_zookeeper_args(args: &ZookeeperArgs) -> Result<()> {
    validate_znode_path(&args.path)?;
    if args.concurrency == 0 {
        bail!("concurrency must be greater than zero");
    }
    if args.session_timeout == 0 {
        bail!("session timeout must be greater than zero");
    }
    Ok(())
}

fn validate_zookeeper_db_args(args: &ZookeeperDbArgs) -> Result<()> {
    validate_znode_path(&args.path)?;
    if args.max_buffer_bytes == 0 {
        bail!("max buffer bytes must be greater than zero");
    }
    Ok(())
}

fn validate_znode_path(path: &str) -> Result<()> {
    if !path.starts_with('/') {
        bail!("path must be absolute: {path}");
    }
    if path.len() > 1 && path.ends_with('/') {
        bail!("path must not end with '/': {path}");
    }
    Ok(())
}

fn validate_leveldb_args(args: &LeveldbArgs) -> Result<()> {
    if matches!(args.prefix_bytes, Some(0)) {
        bail!("prefix bytes must be greater than zero");
    }
    if matches!(args.delimiter.as_deref(), Some("")) {
        bail!("delimiter must not be empty");
    }
    if let Some(name) = args.comparator_name.as_deref() {
        leveldb::validate_comparator_name(name)?;
    }
    Ok(())
}

async fn connect(args: &ZookeeperArgs) -> Result<Client> {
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
        let args = ZookeeperArgs {
            server: "localhost:2181".to_owned(),
            path: "services".to_owned(),
            auth: vec![],
            session_timeout: 10,
            concurrency: 32,
        };
        assert!(validate_zookeeper_args(&args).is_err());
    }

    #[test]
    fn rejects_zero_width_leveldb_prefix() {
        let args = LeveldbArgs {
            db_path: "/tmp/db".into(),
            delimiter: None,
            prefix_bytes: Some(0),
            comparator_name: None,
        };
        assert!(validate_leveldb_args(&args).is_err());
    }

    #[test]
    fn parses_offline_zookeeper_defaults() {
        let cli = Cli::try_parse_from([
            "ncdu-kv",
            "zookeeper-db",
            "--data-dir",
            "/var/lib/zookeeper",
        ])
        .unwrap();
        let Command::ZookeeperDb(args) = cli.command else {
            panic!("expected zookeeper-db command");
        };

        assert_eq!(args.path, "/");
        assert_eq!(
            args.max_buffer_bytes,
            zookeeper_db::DEFAULT_MAX_BUFFER_BYTES
        );
        assert!(args.data_log_dir.is_none());
    }
}
