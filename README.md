# ncdu-kv

`ncdu-kv` is a read-only, ncdu-like terminal UI for finding large prefixes in
ZooKeeper or an offline LevelDB database. It sums each subtree's value bytes
and sorts children from largest to smallest.

For ZooKeeper, the reported size is the sum of znode `dataLength` values. It
excludes path names, ACLs, protocol overhead, snapshots, transaction logs, and
other server storage. The scan reads a live tree and is not a transactional
snapshot.

For LevelDB, the reported size is the sum of logical value lengths. Key bytes,
SST compression, obsolete versions, tombstones, and storage overhead are not
included.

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
target/x86_64-unknown-linux-musl/release/ncdu-kv
target/aarch64-unknown-linux-musl/release/ncdu-kv
```

## Usage

### ZooKeeper

```sh
# Scan the whole tree
./target/release/ncdu-kv zookeeper --server localhost:2181

# Start at one prefix
./target/release/ncdu-kv zookeeper --server zk1:2181,zk2:2181 --path /services

# Digest authentication (quote to avoid shell interpretation)
./target/release/ncdu-kv zookeeper --server zk1:2181 --auth 'digest:user:password'
```

ZooKeeper options:

```text
-s, --server <SERVER>                 ZooKeeper connection string [default: localhost:2181]
-p, --path <PATH>                     Root znode to scan [default: /]
    --auth <SCHEME:CREDENTIALS>        Authentication; may be repeated
    --session-timeout <SECONDS>        Session timeout [default: 10]
-c, --concurrency <CONCURRENCY>        Concurrent reads [default: 32]
```

### LevelDB

The database must be offline. `ncdu-kv` locks the source, creates a temporary
shadow, and opens only the shadow so LevelDB recovery or compaction cannot
modify the source directory. Database files are copied into the shadow; ensure
the filesystem containing the source or system temporary directory has enough
free space for a full copy.

Group keys with a delimiter:

```sh
./target/release/ncdu-kv leveldb \
  --db-path /data/app.db \
  --delimiter '/'
```

Group binary keys by a fixed number of bytes:

```sh
./target/release/ncdu-kv leveldb \
  --db-path /data/app.db \
  --prefix-bytes 2
```

If a database persisted a custom comparator name but still uses bytewise
ordering, pass its exact name:

```sh
./target/release/ncdu-kv leveldb \
  --db-path /data/app.db \
  --delimiter ':' \
  --comparator-name com.example.NamedBytewiseComparator
```

`--comparator-name` changes only the persisted comparator identity. It does not
implement custom ordering. Using it for a comparator whose behavior is not
bytewise can produce incorrect results and is rejected by contract.

LevelDB options:

```text
    --db-path <DIRECTORY>              Existing offline LevelDB directory
    --delimiter <DELIMITER>            Key delimiter [default: /]
    --prefix-bytes <BYTES>             Bytes per prefix level
    --comparator-name <NAME>           Named comparator with bytewise behavior
```

`--delimiter` and `--prefix-bytes` are mutually exclusive. Empty and repeated
delimiter segments are retained. UTF-8 key segments are displayed as quoted
text; other segments use a `0x...` hexadecimal representation.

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
