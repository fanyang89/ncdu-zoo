# ncdu-zoo

`ncdu-zoo` is a read-only, ncdu-like terminal UI for finding large prefixes in
ZooKeeper. It recursively scans a znode tree, sums each subtree's data bytes,
and sorts children from largest to smallest.

The reported size is the sum of ZooKeeper `dataLength` values. It excludes path
names, ACLs, protocol overhead, snapshots, transaction logs, and other server
storage. The scan reads a live tree and is not a transactional snapshot.

## Build

```sh
cargo build --release
```

### Static musl binaries

Install Zig and `cargo-zigbuild`, then add the Rust targets once:

```sh
cargo install cargo-zigbuild
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
```

Build one architecture directly or with the included Cargo aliases:

```sh
cargo zigbuild --release --target x86_64-unknown-linux-musl
cargo zigbuild-musl-x86_64
cargo zigbuild-musl-aarch64
```

With [Task](https://taskfile.dev/), build one target or both supported targets:

```sh
task build-musl
task build-musl TARGET=aarch64-unknown-linux-musl
task build-musl-all
```

The binaries are written to:

```text
target/x86_64-unknown-linux-musl/release/ncdu-zoo
target/aarch64-unknown-linux-musl/release/ncdu-zoo
```

## Usage

```sh
# Scan the whole tree
./target/release/ncdu-zoo --server localhost:2181

# Start at one prefix
./target/release/ncdu-zoo --server zk1:2181,zk2:2181 --path /services

# Digest authentication (quote to avoid shell interpretation)
./target/release/ncdu-zoo --server zk1:2181 --auth 'digest:user:password'
```

Options:

```text
-s, --server <SERVER>                 ZooKeeper connection string [default: localhost:2181]
-p, --path <PATH>                     Root znode to scan [default: /]
    --auth <SCHEME:CREDENTIALS>        Authentication; may be repeated
    --session-timeout <SECONDS>        Session timeout [default: 10]
-c, --concurrency <CONCURRENCY>        Concurrent reads [default: 32]
```

Keys:

| Key | Action |
| --- | --- |
| `j`, `k`, arrows | Move selection |
| `Enter`, `l`, Right | Open selected prefix |
| `h`, Left, Backspace | Go to parent |
| `g`, `G` | Jump to first or last row |
| `r` | Rescan from the configured root |
| `q`, Esc | Quit |

Rows marked with `!` contain nodes that could not be read, usually because of
ACLs or concurrent deletion. Their totals are incomplete.

## Related projects

- [zk-xui](https://github.com/jmecn/zk-xui) provides general ZooKeeper GUI/TUI browsing and editing, but not aggregated subtree sizes.
- [jackhanna](https://github.com/o19s/jackhanna) provides a non-interactive `du` command for ZooKeeper.
