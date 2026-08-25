use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufReader, Cursor, Read},
    path::{Path, PathBuf},
};

use adler2::{Adler32, adler32_slice};
use anyhow::{Context, Result, anyhow, bail};
use flate2::read::MultiGzDecoder;
use snap::raw::Decoder as SnappyDecoder;

use crate::{jute::Reader as JuteReader, model::Node};

pub const DEFAULT_MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;

const FORMAT_VERSION: i32 = 2;
const SNAP_MAGIC: i32 = i32::from_be_bytes(*b"ZKSN");
const LOG_MAGIC: i32 = i32::from_be_bytes(*b"ZKLG");
const XERIAL_HEADER: [u8; 16] = [
    0x82, b'S', b'N', b'A', b'P', b'P', b'Y', 0, 0, 0, 0, 1, 0, 0, 0, 1,
];
const MAX_SNAPSHOT_TRAILER: u64 = 4096;
const MAX_SNAPPY_CHUNK: usize = 1024 * 1024;
const MAX_SNAPPY_DECOMPRESSED_CHUNK: usize = 1024 * 1024;

const OP_ERROR: i32 = -1;
const OP_CREATE_SESSION: i32 = -10;
const OP_CLOSE_SESSION: i32 = -11;
const OP_CREATE: i32 = 1;
const OP_DELETE: i32 = 2;
const OP_SET_DATA: i32 = 5;
const OP_SET_ACL: i32 = 7;
const OP_CHECK: i32 = 13;
const OP_MULTI: i32 = 14;
const OP_CREATE2: i32 = 15;
const OP_RECONFIG: i32 = 16;
const OP_CREATE_CONTAINER: i32 = 19;
const OP_DELETE_CONTAINER: i32 = 20;
const OP_CREATE_TTL: i32 = 21;

pub fn scan(
    data_dir: &Path,
    data_log_dir: &Path,
    root_path: &str,
    max_buffer_bytes: usize,
) -> Result<Node> {
    let snapshot_dir = version_dir(data_dir, "data directory")?;
    let log_dir = version_dir(data_log_dir, "transaction log directory")?;
    if snapshot_dir != log_dir {
        reject_mixed_directory(&snapshot_dir, "log.", "snapshot directory")?;
        reject_mixed_directory(&log_dir, "snapshot.", "transaction log directory")?;
    }

    let snapshots = data_files(&snapshot_dir, "snapshot", true)?;
    let logs = data_files(&log_dir, "log", false)?;
    if snapshots.is_empty() {
        bail!("no snapshot found in {}", snapshot_dir.display());
    }

    let limits = crate::jute::Limits {
        max_buffer_bytes,
        max_collection_items: max_buffer_bytes,
    };
    let (mut database, snapshot_zxid) = load_latest_snapshot(&snapshots, limits)?;
    replay_logs(&logs, snapshot_zxid, &mut database, limits)?;
    database.into_tree(root_path)
}

fn version_dir(parent: &Path, label: &str) -> Result<PathBuf> {
    let path = parent.join("version-2");
    let path = fs::canonicalize(&path)
        .with_context(|| format!("failed to open {label} {}", path.display()))?;
    if !path.is_dir() {
        bail!("{label} is not a directory: {}", path.display());
    }
    Ok(path)
}

fn reject_mixed_directory(directory: &Path, prefix: &str, label: &str) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            bail!(
                "{label} {} contains an unexpected {} file",
                directory.display(),
                prefix.trim_end_matches('.')
            );
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct DataFile {
    path: PathBuf,
    zxid: i64,
}

fn data_files(directory: &Path, prefix: &str, compressed: bool) -> Result<Vec<DataFile>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(zxid) = parse_data_file_name(&name, prefix, compressed) else {
            continue;
        };
        files.push(DataFile {
            path: entry.path(),
            zxid,
        });
    }
    files.sort_by_key(|file| file.zxid);
    Ok(files)
}

fn parse_data_file_name(name: &str, prefix: &str, compressed: bool) -> Option<i64> {
    let mut parts = name.split('.');
    if parts.next()? != prefix {
        return None;
    }
    let zxid = i64::from_str_radix(parts.next()?, 16).ok()?;
    match (parts.next(), parts.next(), compressed) {
        (None, None, _) => Some(zxid),
        (Some("gz" | "snappy"), None, true) => Some(zxid),
        _ => None,
    }
}

fn load_latest_snapshot(
    snapshots: &[DataFile],
    limits: crate::jute::Limits,
) -> Result<(Database, i64)> {
    let mut failures = Vec::new();
    for snapshot in snapshots.iter().rev() {
        match load_snapshot(&snapshot.path, limits) {
            Ok(database) => return Ok((database, snapshot.zxid)),
            Err(error) => failures.push(format!("{}: {error:#}", snapshot.path.display())),
        }
    }
    bail!(
        "no valid ZooKeeper snapshot found:\n{}",
        failures.join("\n")
    )
}

fn load_snapshot(path: &Path, limits: crate::jute::Limits) -> Result<Database> {
    let file =
        File::open(path).with_context(|| format!("failed to open snapshot {}", path.display()))?;
    let input: Box<dyn Read> = match path.extension().and_then(|extension| extension.to_str()) {
        Some("gz") => Box::new(MultiGzDecoder::new(BufReader::new(file))),
        Some("snappy") => Box::new(XerialSnappyReader::new(BufReader::new(file))?),
        _ => Box::new(BufReader::new(file)),
    };
    let mut archive = JuteReader::with_limits(AdlerReader::new(input), limits);

    read_file_header(&mut archive, SNAP_MAGIC, "snapshot")?;
    let session_count = archive.read_count("session")?;
    for _ in 0..session_count {
        archive.read_i64()?;
        archive.read_i32()?;
    }
    read_acl_cache(&mut archive)?;

    let mut database = Database::default();
    loop {
        let path = required_string(&mut archive, "snapshot path")?;
        if path == "/" {
            break;
        }
        let data_length = archive.skip_buffer()?.unwrap_or(0) as u64;
        archive.read_i64()?; // ACL cache key
        let ephemeral_owner = read_stat_persisted(&mut archive)?;
        database.insert_snapshot_node(path, data_length, ephemeral_owner)?;
    }
    if !database.nodes.contains_key("/") {
        bail!("snapshot does not contain the root znode");
    }

    read_snapshot_seal(&mut archive)?;
    let checksum = archive.get_ref().checksum();
    let mut tracked = archive.into_inner();
    let mut trailer = Vec::new();
    tracked
        .by_ref()
        .take(MAX_SNAPSHOT_TRAILER + 1)
        .read_to_end(&mut trailer)?;
    if trailer.len() as u64 > MAX_SNAPSHOT_TRAILER {
        bail!("snapshot trailer exceeds {MAX_SNAPSHOT_TRAILER} bytes");
    }
    validate_snapshot_trailer(&trailer, checksum)?;
    Ok(database)
}

fn read_file_header<R: Read>(
    archive: &mut JuteReader<R>,
    expected_magic: i32,
    kind: &str,
) -> Result<()> {
    let magic = archive.read_i32()?;
    if magic != expected_magic {
        bail!("invalid {kind} magic: 0x{magic:08x}");
    }
    let version = archive.read_i32()?;
    if version != FORMAT_VERSION {
        bail!("unsupported {kind} format version: {version}");
    }
    archive.read_i64()?; // database ID
    Ok(())
}

fn read_acl_cache<R: Read>(archive: &mut JuteReader<R>) -> Result<()> {
    let count = archive.read_map_len()?;
    for _ in 0..count {
        archive.read_i64()?;
        read_acl_vector(archive)?;
    }
    Ok(())
}

fn read_acl_vector<R: Read>(archive: &mut JuteReader<R>) -> Result<()> {
    let count = archive
        .read_vector_len()?
        .ok_or_else(|| anyhow!("ACL vector cannot be null"))?;
    for _ in 0..count {
        archive.read_i32()?;
        archive
            .skip_buffer()?
            .ok_or_else(|| anyhow!("ACL scheme cannot be null"))?;
        archive
            .skip_buffer()?
            .ok_or_else(|| anyhow!("ACL ID cannot be null"))?;
    }
    Ok(())
}

fn read_stat_persisted<R: Read>(archive: &mut JuteReader<R>) -> Result<i64> {
    archive.read_i64()?; // czxid
    archive.read_i64()?; // mzxid
    archive.read_i64()?; // ctime
    archive.read_i64()?; // mtime
    archive.read_i32()?; // version
    archive.read_i32()?; // cversion
    archive.read_i32()?; // aversion
    let ephemeral_owner = archive.read_i64()?;
    archive.read_i64()?; // pzxid
    Ok(ephemeral_owner)
}

fn read_snapshot_seal<R: Read>(archive: &mut JuteReader<AdlerReader<R>>) -> Result<()> {
    let actual = archive.get_ref().checksum();
    let expected = archive.read_i64()?;
    if expected < 0 || expected as u64 != u64::from(actual) {
        bail!("snapshot checksum mismatch");
    }
    if required_string(archive, "snapshot seal")? != "/" {
        bail!("invalid snapshot seal");
    }
    Ok(())
}

fn validate_snapshot_trailer(bytes: &[u8], initial_checksum: u32) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let digest_result = validate_digest_trailer(bytes, initial_checksum);
    let last_zxid_result = validate_last_zxid_trailer(bytes, initial_checksum);
    if digest_result.is_ok() || last_zxid_result.is_ok() {
        return Ok(());
    }
    bail!(
        "invalid snapshot trailer: digest form: {}; last-zxid form: {}",
        digest_result.unwrap_err(),
        last_zxid_result.unwrap_err()
    )
}

fn validate_digest_trailer(bytes: &[u8], initial_checksum: u32) -> Result<()> {
    let tracked = AdlerReader::with_checksum(Cursor::new(bytes), initial_checksum);
    let mut archive = JuteReader::new(tracked);
    archive.read_i64()?; // digest zxid
    let version = archive.read_i32()?;
    if version < 2 {
        let digest = required_string(&mut archive, "snapshot digest")?;
        i64::from_str_radix(&digest, 16).context("invalid hexadecimal snapshot digest")?;
    } else {
        archive.read_i64()?;
    }
    read_snapshot_seal(&mut archive)?;
    if archive.get_ref().bytes_read() < bytes.len() {
        archive.read_i64()?;
        read_snapshot_seal(&mut archive)?;
    }
    ensure_trailer_consumed(&archive, bytes.len())
}

fn validate_last_zxid_trailer(bytes: &[u8], initial_checksum: u32) -> Result<()> {
    let tracked = AdlerReader::with_checksum(Cursor::new(bytes), initial_checksum);
    let mut archive = JuteReader::new(tracked);
    archive.read_i64()?;
    read_snapshot_seal(&mut archive)?;
    ensure_trailer_consumed(&archive, bytes.len())
}

fn ensure_trailer_consumed<R: Read>(
    archive: &JuteReader<AdlerReader<R>>,
    length: usize,
) -> Result<()> {
    if archive.get_ref().bytes_read() != length {
        bail!("snapshot trailer has trailing bytes");
    }
    Ok(())
}

fn replay_logs(
    logs: &[DataFile],
    snapshot_zxid: i64,
    database: &mut Database,
    limits: crate::jute::Limits,
) -> Result<()> {
    if logs.is_empty() {
        return Ok(());
    }
    let first = logs
        .iter()
        .rposition(|log| log.zxid <= snapshot_zxid)
        .unwrap_or(0);
    let mut highest_zxid = snapshot_zxid;
    for (index, log) in logs[first..].iter().enumerate() {
        let is_last = first + index + 1 == logs.len();
        replay_log_file(
            log,
            snapshot_zxid,
            &mut highest_zxid,
            database,
            is_last,
            limits,
        )?;
    }
    Ok(())
}

fn replay_log_file(
    log: &DataFile,
    snapshot_zxid: i64,
    highest_zxid: &mut i64,
    database: &mut Database,
    is_last: bool,
    limits: crate::jute::Limits,
) -> Result<()> {
    if log.path.metadata()?.len() == 0 && is_last {
        return Ok(());
    }
    let file = File::open(&log.path)
        .with_context(|| format!("failed to open transaction log {}", log.path.display()))?;
    let mut archive = JuteReader::new(BufReader::new(file));
    read_file_header(&mut archive, LOG_MAGIC, "transaction log")
        .with_context(|| format!("invalid transaction log {}", log.path.display()))?;
    let mut input = archive.into_inner();

    loop {
        let Some(checksum_bytes) = read_array_or_tail::<8>(&mut input)? else {
            break;
        };
        let checksum = i64::from_be_bytes(checksum_bytes);
        let Some(length_bytes) = read_array_or_tail::<4>(&mut input)? else {
            break;
        };
        let length = i32::from_be_bytes(length_bytes);
        if length == 0 {
            break;
        }
        if length < 0 {
            bail!(
                "invalid transaction length {length} in {}",
                log.path.display()
            );
        }
        let length = usize::try_from(length)?;
        if length > limits.max_buffer_bytes {
            bail!(
                "transaction length {length} exceeds limit in {}",
                log.path.display()
            );
        }
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(length)
            .context("failed to allocate transaction payload")?;
        payload.resize(length, 0);
        if !read_exact_or_tail(&mut input, &mut payload)? {
            break;
        }
        let Some(end) = read_array_or_tail::<1>(&mut input)? else {
            break;
        };
        if end[0] != b'B' {
            break;
        }
        if checksum < 0 || checksum as u64 != u64::from(adler32_slice(&payload)) {
            bail!("transaction checksum mismatch in {}", log.path.display());
        }

        let transaction = decode_transaction(&payload)
            .with_context(|| format!("invalid transaction in {}", log.path.display()))?;
        if transaction.zxid <= snapshot_zxid {
            continue;
        }
        if transaction.zxid <= *highest_zxid {
            bail!(
                "transaction zxid 0x{:x} is not newer than 0x{:x}",
                transaction.zxid,
                highest_zxid
            );
        }
        database.apply(transaction.client_id, transaction.operation);
        *highest_zxid = transaction.zxid;
    }
    Ok(())
}

fn read_array_or_tail<const N: usize>(reader: &mut impl Read) -> Result<Option<[u8; N]>> {
    let mut bytes = [0; N];
    if !read_exact_or_tail(reader, &mut bytes)? {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn read_exact_or_tail(reader: &mut impl Read, bytes: &mut [u8]) -> Result<bool> {
    let mut offset = 0;
    while offset < bytes.len() {
        match reader.read(&mut bytes[offset..]) {
            Ok(0) => return Ok(false),
            Ok(read) => offset += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

#[derive(Debug)]
struct Transaction {
    client_id: i64,
    zxid: i64,
    operation: Operation,
}

#[derive(Debug)]
enum Operation {
    Create {
        path: String,
        data_length: u64,
        ephemeral: bool,
    },
    Delete(String),
    SetData {
        path: String,
        data_length: u64,
    },
    CloseSession(Vec<String>),
    Multi(Vec<Operation>),
    None,
}

fn decode_transaction(payload: &[u8]) -> Result<Transaction> {
    let mut archive = JuteReader::new(Cursor::new(payload));
    let client_id = archive.read_i64()?;
    archive.read_i32()?; // client transaction ID
    let zxid = archive.read_i64()?;
    archive.read_i64()?; // time
    let operation_type = archive.read_i32()?;
    let body_offset = archive.get_ref().position() as usize;
    let operation = parse_operation(operation_type, &payload[body_offset..], true)?;
    Ok(Transaction {
        client_id,
        zxid,
        operation,
    })
}

fn parse_operation(operation_type: i32, body: &[u8], allow_digest: bool) -> Result<Operation> {
    match operation_type {
        OP_CREATE | OP_CREATE2 => parse_create(body, true, allow_digest)
            .or_else(|_| parse_create(body, false, allow_digest)),
        OP_CREATE_CONTAINER => parse_create_container(body, allow_digest),
        OP_CREATE_TTL => parse_create_ttl(body, allow_digest),
        OP_DELETE | OP_DELETE_CONTAINER => {
            let mut archive = body_reader(body);
            let path = required_string(&mut archive, "delete path")?;
            finish_transaction_body(&mut archive, body.len(), allow_digest)?;
            Ok(Operation::Delete(path))
        }
        OP_SET_DATA | OP_RECONFIG => {
            let mut archive = body_reader(body);
            let path = required_string(&mut archive, "set-data path")?;
            let data_length = archive.skip_buffer()?.unwrap_or(0) as u64;
            archive.read_i32()?;
            finish_transaction_body(&mut archive, body.len(), allow_digest)?;
            Ok(Operation::SetData { path, data_length })
        }
        OP_SET_ACL => {
            let mut archive = body_reader(body);
            required_string(&mut archive, "set-ACL path")?;
            read_acl_vector(&mut archive)?;
            archive.read_i32()?;
            finish_transaction_body(&mut archive, body.len(), allow_digest)?;
            Ok(Operation::None)
        }
        OP_CHECK => {
            let mut archive = body_reader(body);
            required_string(&mut archive, "check path")?;
            archive.read_i32()?;
            finish_transaction_body(&mut archive, body.len(), allow_digest)?;
            Ok(Operation::None)
        }
        OP_CREATE_SESSION => {
            let mut archive = body_reader(body);
            archive.read_i32()?;
            finish_transaction_body(&mut archive, body.len(), allow_digest)?;
            Ok(Operation::None)
        }
        OP_CLOSE_SESSION => parse_close_session(body, allow_digest),
        OP_ERROR => {
            let mut archive = body_reader(body);
            archive.read_i32()?;
            finish_transaction_body(&mut archive, body.len(), allow_digest)?;
            Ok(Operation::None)
        }
        OP_MULTI => parse_multi(body, allow_digest),
        _ => bail!("unsupported ZooKeeper transaction type: {operation_type}"),
    }
}

fn parse_create(body: &[u8], with_parent_version: bool, allow_digest: bool) -> Result<Operation> {
    let mut archive = body_reader(body);
    let path = required_string(&mut archive, "create path")?;
    let data_length = archive.skip_buffer()?.unwrap_or(0) as u64;
    read_acl_vector(&mut archive)?;
    let ephemeral = archive.read_bool()?;
    if with_parent_version {
        archive.read_i32()?;
    }
    finish_transaction_body(&mut archive, body.len(), allow_digest)?;
    Ok(Operation::Create {
        path,
        data_length,
        ephemeral,
    })
}

fn parse_create_container(body: &[u8], allow_digest: bool) -> Result<Operation> {
    let mut archive = body_reader(body);
    let path = required_string(&mut archive, "container path")?;
    let data_length = archive.skip_buffer()?.unwrap_or(0) as u64;
    read_acl_vector(&mut archive)?;
    archive.read_i32()?;
    finish_transaction_body(&mut archive, body.len(), allow_digest)?;
    Ok(Operation::Create {
        path,
        data_length,
        ephemeral: false,
    })
}

fn parse_create_ttl(body: &[u8], allow_digest: bool) -> Result<Operation> {
    let mut archive = body_reader(body);
    let path = required_string(&mut archive, "TTL path")?;
    let data_length = archive.skip_buffer()?.unwrap_or(0) as u64;
    read_acl_vector(&mut archive)?;
    archive.read_i32()?;
    archive.read_i64()?;
    finish_transaction_body(&mut archive, body.len(), allow_digest)?;
    Ok(Operation::Create {
        path,
        data_length,
        ephemeral: false,
    })
}

fn parse_close_session(body: &[u8], allow_digest: bool) -> Result<Operation> {
    if body.is_empty() {
        return Ok(Operation::CloseSession(Vec::new()));
    }

    let vector_result = (|| {
        let mut archive = body_reader(body);
        let count = archive
            .read_vector_len()?
            .ok_or_else(|| anyhow!("close-session path vector cannot be null"))?;
        let mut paths = Vec::new();
        for _ in 0..count {
            let path = required_string(&mut archive, "close-session path")?;
            if path == "/" || !path.starts_with('/') {
                bail!("invalid close-session path: {path}");
            }
            paths.push(path);
        }
        finish_transaction_body(&mut archive, body.len(), allow_digest)?;
        Ok(Operation::CloseSession(paths))
    })();
    if vector_result.is_ok() {
        return vector_result;
    }

    if allow_digest && body.len() == 12 {
        let mut archive = body_reader(body);
        read_transaction_digest(&mut archive)?;
        ensure_body_consumed(&archive, body.len())?;
        return Ok(Operation::CloseSession(Vec::new()));
    }
    vector_result
}

fn parse_multi(body: &[u8], allow_digest: bool) -> Result<Operation> {
    let mut archive = body_reader(body);
    let count = archive
        .read_vector_len()?
        .ok_or_else(|| anyhow!("multi transaction vector cannot be null"))?;
    let mut encoded = Vec::new();
    let mut failed = false;
    for _ in 0..count {
        let operation_type = archive.read_i32()?;
        let data = archive
            .read_buffer()?
            .ok_or_else(|| anyhow!("multi transaction body cannot be null"))?;
        failed |= operation_type == OP_ERROR;
        encoded.push((operation_type, data));
    }
    finish_transaction_body(&mut archive, body.len(), allow_digest)?;
    let operations = encoded
        .into_iter()
        .map(|(operation_type, data)| parse_operation(operation_type, &data, false))
        .collect::<Result<Vec<_>>>()?;
    if failed {
        Ok(Operation::None)
    } else {
        Ok(Operation::Multi(operations))
    }
}

fn finish_transaction_body(
    archive: &mut JuteReader<Cursor<&[u8]>>,
    total_length: usize,
    allow_digest: bool,
) -> Result<()> {
    let consumed = archive.get_ref().position() as usize;
    let remaining = total_length
        .checked_sub(consumed)
        .ok_or_else(|| anyhow!("transaction parser consumed too many bytes"))?;
    if remaining == 0 {
        return Ok(());
    }
    if allow_digest && remaining == 12 {
        read_transaction_digest(archive)?;
        return ensure_body_consumed(archive, total_length);
    }
    bail!("transaction has {remaining} unexpected trailing bytes")
}

fn body_reader(body: &[u8]) -> JuteReader<Cursor<&[u8]>> {
    JuteReader::with_limits(
        Cursor::new(body),
        crate::jute::Limits {
            max_buffer_bytes: body.len(),
            max_collection_items: body.len(),
        },
    )
}

fn read_transaction_digest<R: Read>(archive: &mut JuteReader<R>) -> Result<()> {
    archive.read_i32()?;
    archive.read_i64()?;
    Ok(())
}

fn ensure_body_consumed(archive: &JuteReader<Cursor<&[u8]>>, total_length: usize) -> Result<()> {
    if archive.get_ref().position() as usize != total_length {
        bail!("transaction has trailing bytes");
    }
    Ok(())
}

fn required_string<R: Read>(archive: &mut JuteReader<R>, field: &str) -> Result<String> {
    archive
        .read_string()?
        .ok_or_else(|| anyhow!("{field} cannot be null"))
}

#[derive(Clone, Copy, Debug)]
struct StoredNode {
    data_length: u64,
    ephemeral_owner: i64,
}

#[derive(Debug, Default)]
struct Database {
    nodes: HashMap<String, StoredNode>,
    ephemerals: HashMap<i64, HashSet<String>>,
}

impl Database {
    #[cfg(test)]
    fn empty() -> Self {
        Self {
            nodes: HashMap::from([(
                "/".to_owned(),
                StoredNode {
                    data_length: 0,
                    ephemeral_owner: 0,
                },
            )]),
            ephemerals: HashMap::new(),
        }
    }

    fn insert_snapshot_node(
        &mut self,
        path: String,
        data_length: u64,
        ephemeral_owner: i64,
    ) -> Result<()> {
        let path = if path.is_empty() {
            "/".to_owned()
        } else {
            path
        };
        if path != "/" {
            let parent = parent_path(&path).ok_or_else(|| anyhow!("invalid znode path: {path}"))?;
            if !self.nodes.contains_key(parent) {
                bail!("snapshot znode {path} is missing parent {parent}");
            }
        }
        if self
            .nodes
            .insert(
                path.clone(),
                StoredNode {
                    data_length,
                    ephemeral_owner,
                },
            )
            .is_some()
        {
            bail!("duplicate znode in snapshot: {path}");
        }
        if ephemeral_owner != 0 {
            self.ephemerals
                .entry(ephemeral_owner)
                .or_default()
                .insert(path);
        }
        Ok(())
    }

    fn apply(&mut self, client_id: i64, operation: Operation) {
        match operation {
            Operation::Create {
                path,
                data_length,
                ephemeral,
            } => self.create(path, data_length, if ephemeral { client_id } else { 0 }),
            Operation::Delete(path) => self.delete(&path),
            Operation::SetData { path, data_length } => {
                if let Some(node) = self.nodes.get_mut(&path) {
                    node.data_length = data_length;
                }
            }
            Operation::CloseSession(paths) => {
                for path in paths {
                    self.delete(&path);
                }
                if let Some(paths) = self.ephemerals.remove(&client_id) {
                    for path in paths {
                        self.delete(&path);
                    }
                }
            }
            Operation::Multi(operations) => {
                for operation in operations {
                    self.apply(client_id, operation);
                }
            }
            Operation::None => {}
        }
    }

    fn create(&mut self, path: String, data_length: u64, ephemeral_owner: i64) {
        let Some(parent) = parent_path(&path) else {
            return;
        };
        if self.nodes.contains_key(&path) || !self.nodes.contains_key(parent) {
            return;
        }
        self.nodes.insert(
            path.clone(),
            StoredNode {
                data_length,
                ephemeral_owner,
            },
        );
        if ephemeral_owner != 0 {
            self.ephemerals
                .entry(ephemeral_owner)
                .or_default()
                .insert(path);
        }
    }

    fn delete(&mut self, path: &str) {
        let Some(node) = self.nodes.remove(path) else {
            return;
        };
        if node.ephemeral_owner != 0
            && let Some(paths) = self.ephemerals.get_mut(&node.ephemeral_owner)
        {
            paths.remove(path);
            if paths.is_empty() {
                self.ephemerals.remove(&node.ephemeral_owner);
            }
        }
    }

    fn into_tree(self, root_path: &str) -> Result<Node> {
        if !self.nodes.contains_key(root_path) {
            bail!("znode does not exist in restored database: {root_path}");
        }
        let mut nodes = self
            .nodes
            .into_iter()
            .filter(|(path, _)| is_descendant_or_same(path, root_path))
            .map(|(path, node)| {
                (
                    path,
                    TreeNode {
                        own_bytes: node.data_length,
                        children: Vec::new(),
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        let paths = nodes.keys().cloned().collect::<Vec<_>>();
        for path in paths {
            if path == root_path {
                continue;
            }
            let parent = parent_path(&path)
                .ok_or_else(|| anyhow!("restored znode has invalid path: {path}"))?;
            nodes
                .get_mut(parent)
                .ok_or_else(|| anyhow!("restored znode {path} is missing parent {parent}"))?
                .children
                .push(path);
        }
        build_tree(root_path, &mut nodes)
    }
}

#[derive(Debug)]
struct TreeNode {
    own_bytes: u64,
    children: Vec<String>,
}

fn build_tree(path: &str, nodes: &mut HashMap<String, TreeNode>) -> Result<Node> {
    let raw = nodes
        .remove(path)
        .ok_or_else(|| anyhow!("restored database is missing {path}"))?;
    let mut children = raw
        .children
        .iter()
        .map(|child| build_tree(child, nodes))
        .collect::<Result<Vec<_>>>()?;
    children.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(Node {
        name: node_name(path),
        path: path.to_owned(),
        own_bytes: raw.own_bytes,
        total_bytes: raw.own_bytes + children.iter().map(|child| child.total_bytes).sum::<u64>(),
        total_items: 1 + children.iter().map(|child| child.total_items).sum::<u64>(),
        unreadable_items: 0,
        children,
    })
}

fn parent_path(path: &str) -> Option<&str> {
    let slash = path.rfind('/')?;
    if slash == 0 {
        Some("/")
    } else {
        Some(&path[..slash])
    }
}

fn is_descendant_or_same(path: &str, root: &str) -> bool {
    root == "/"
        || path == root
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn node_name(path: &str) -> String {
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("/")
        .to_owned()
}

struct AdlerReader<R> {
    inner: R,
    checksum: Adler32,
    bytes_read: usize,
}

impl<R> AdlerReader<R> {
    fn new(inner: R) -> Self {
        Self::with_checksum(inner, 1)
    }

    fn with_checksum(inner: R, checksum: u32) -> Self {
        Self {
            inner,
            checksum: Adler32::from_checksum(checksum),
            bytes_read: 0,
        }
    }

    fn checksum(&self) -> u32 {
        self.checksum.checksum()
    }

    fn bytes_read(&self) -> usize {
        self.bytes_read
    }
}

impl<R: Read> Read for AdlerReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.checksum.write_slice(&buffer[..read]);
        self.bytes_read += read;
        Ok(read)
    }
}

struct XerialSnappyReader<R> {
    inner: R,
    decoded: Vec<u8>,
    offset: usize,
    finished: bool,
}

impl<R: Read> XerialSnappyReader<R> {
    fn new(mut inner: R) -> Result<Self> {
        let mut header = [0; XERIAL_HEADER.len()];
        inner.read_exact(&mut header)?;
        validate_xerial_header(&header)?;
        Ok(Self {
            inner,
            decoded: Vec::new(),
            offset: 0,
            finished: false,
        })
    }

    fn read_chunk(&mut self) -> io::Result<bool> {
        loop {
            let Some(length_bytes) = read_array_or_eof::<4>(&mut self.inner)? else {
                self.finished = true;
                return Ok(false);
            };
            if length_bytes == XERIAL_HEADER[..4] {
                let mut header = [0; XERIAL_HEADER.len()];
                header[..4].copy_from_slice(&length_bytes);
                self.inner.read_exact(&mut header[4..])?;
                validate_xerial_header(&header).map_err(invalid_data)?;
                continue;
            }

            let length = u32::from_be_bytes(length_bytes) as usize;
            if length == 0 || length > MAX_SNAPPY_CHUNK {
                return Err(invalid_data(format!(
                    "invalid Snappy chunk length: {length}"
                )));
            }
            let mut compressed = vec![0; length];
            self.inner.read_exact(&mut compressed)?;
            let decoded_length = snap::raw::decompress_len(&compressed).map_err(invalid_data)?;
            if decoded_length > MAX_SNAPPY_DECOMPRESSED_CHUNK {
                return Err(invalid_data(format!(
                    "Snappy chunk expands to {decoded_length} bytes"
                )));
            }
            self.decoded.resize(decoded_length, 0);
            let decoded = SnappyDecoder::new()
                .decompress(&compressed, &mut self.decoded)
                .map_err(invalid_data)?;
            self.decoded.truncate(decoded);
            self.offset = 0;
            return Ok(true);
        }
    }
}

impl<R: Read> Read for XerialSnappyReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        while self.offset == self.decoded.len() {
            if self.finished || !self.read_chunk()? {
                return Ok(0);
            }
        }
        let length = buffer.len().min(self.decoded.len() - self.offset);
        buffer[..length].copy_from_slice(&self.decoded[self.offset..self.offset + length]);
        self.offset += length;
        Ok(length)
    }
}

fn validate_xerial_header(header: &[u8; 16]) -> Result<()> {
    if header[..8] != XERIAL_HEADER[..8] {
        bail!("invalid Xerial Snappy magic");
    }
    let version = i32::from_be_bytes(header[8..12].try_into().unwrap());
    let compatible = i32::from_be_bytes(header[12..16].try_into().unwrap());
    if version < 1 || compatible > 1 {
        bail!("unsupported Xerial Snappy version {version}/{compatible}");
    }
    Ok(())
}

fn read_array_or_eof<const N: usize>(reader: &mut impl Read) -> io::Result<Option<[u8; N]>> {
    let mut bytes = [0; N];
    match reader.read(&mut bytes[..1])? {
        0 => return Ok(None),
        1 => {}
        _ => unreachable!(),
    }
    reader.read_exact(&mut bytes[1..])?;
    Ok(Some(bytes))
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write};

    use flate2::{Compression, write::GzEncoder};
    use snap::raw::Encoder as SnappyEncoder;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn restores_snapshot_and_replays_transactions() {
        let source = TempDir::new().unwrap();
        let version_dir = source.path().join("version-2");
        fs::create_dir(&version_dir).unwrap();
        let snapshot = encode_snapshot(
            &[("", b"", 0), ("/apps", b"ab", 0), ("/apps/old", b"old", 7)],
            Trailer::None,
        );
        fs::write(version_dir.join("snapshot.1"), &snapshot).unwrap();

        let transactions = vec![
            encode_transaction(1, 2, OP_SET_DATA, |body| {
                write_string(body, "/apps");
                write_buffer(body, b"12345");
                write_i32(body, 1);
                write_digest(body);
            }),
            encode_transaction(1, 3, OP_CREATE, |body| {
                write_create(body, "/apps/new", b"1234567", false);
                write_digest(body);
            }),
            encode_transaction(7, 4, OP_CLOSE_SESSION, |_| {}),
        ];
        fs::write(version_dir.join("log.1"), encode_log(&transactions)).unwrap();
        let before = fs::read(version_dir.join("snapshot.1")).unwrap();

        let tree = scan(source.path(), source.path(), "/", DEFAULT_MAX_BUFFER_BYTES).unwrap();

        assert_eq!(tree.total_items, 3);
        assert_eq!(tree.total_bytes, 12);
        assert_eq!(tree.children[0].path, "/apps");
        assert_eq!(tree.children[0].own_bytes, 5);
        assert_eq!(tree.children[0].children[0].path, "/apps/new");
        assert_eq!(fs::read(version_dir.join("snapshot.1")).unwrap(), before);
    }

    #[test]
    fn reads_gzip_and_xerial_snappy_snapshots_with_trailers() {
        let snapshot = encode_snapshot(
            &[("", b"", 0), ("/value", b"data", 0)],
            Trailer::DigestAndZxid,
        );
        for compression in ["gz", "snappy"] {
            let source = TempDir::new().unwrap();
            let version_dir = source.path().join("version-2");
            fs::create_dir(&version_dir).unwrap();
            let encoded = match compression {
                "gz" => gzip(&snapshot),
                "snappy" => xerial_snappy(&snapshot),
                _ => unreachable!(),
            };
            fs::write(
                version_dir.join(format!("snapshot.1.{compression}")),
                encoded,
            )
            .unwrap();

            let tree = scan(source.path(), source.path(), "/", DEFAULT_MAX_BUFFER_BYTES).unwrap();
            assert_eq!(tree.total_items, 2, "{compression}");
            assert_eq!(tree.total_bytes, 4, "{compression}");
        }
    }

    #[test]
    fn falls_back_to_an_older_valid_snapshot() {
        let source = TempDir::new().unwrap();
        let version_dir = source.path().join("version-2");
        fs::create_dir(&version_dir).unwrap();
        fs::write(
            version_dir.join("snapshot.1"),
            encode_snapshot(&[("", b"", 0), ("/old", b"ok", 0)], Trailer::None),
        )
        .unwrap();
        let mut corrupt = encode_snapshot(&[("", b"", 0), ("/new", b"bad", 0)], Trailer::None);
        corrupt[4] ^= 1;
        fs::write(version_dir.join("snapshot.2"), corrupt).unwrap();

        let tree = scan(source.path(), source.path(), "/", DEFAULT_MAX_BUFFER_BYTES).unwrap();
        assert_eq!(tree.children[0].path, "/old");
    }

    #[test]
    fn supports_separate_snapshot_and_log_directories() {
        let snapshots = TempDir::new().unwrap();
        let logs = TempDir::new().unwrap();
        fs::create_dir(snapshots.path().join("version-2")).unwrap();
        fs::create_dir(logs.path().join("version-2")).unwrap();
        fs::write(
            snapshots.path().join("version-2/snapshot.1"),
            encode_snapshot(&[("", b"", 0)], Trailer::None),
        )
        .unwrap();
        let create = encode_transaction(1, 2, OP_CREATE, |body| {
            write_create(body, "/created", b"abc", false);
        });
        fs::write(logs.path().join("version-2/log.2"), encode_log(&[create])).unwrap();

        let tree = scan(
            snapshots.path(),
            logs.path(),
            "/created",
            DEFAULT_MAX_BUFFER_BYTES,
        )
        .unwrap();
        assert_eq!(tree.total_items, 1);
        assert_eq!(tree.total_bytes, 3);
    }

    #[test]
    fn failed_multi_transaction_changes_nothing() {
        let mut body = Vec::new();
        write_i32(&mut body, 2);
        write_i32(&mut body, OP_CREATE);
        let mut create = Vec::new();
        write_create(&mut create, "/ignored", b"data", false);
        write_buffer(&mut body, &create);
        write_i32(&mut body, OP_ERROR);
        let mut error = Vec::new();
        write_i32(&mut error, -110);
        write_buffer(&mut body, &error);
        let operation = parse_operation(OP_MULTI, &body, true).unwrap();
        let mut database = Database::empty();

        database.apply(1, operation);

        assert!(!database.nodes.contains_key("/ignored"));
    }

    #[test]
    fn supports_create_v0_and_close_session_payloads() {
        let mut create_v0 = Vec::new();
        write_string(&mut create_v0, "/ephemeral");
        write_buffer(&mut create_v0, b"value");
        write_i32(&mut create_v0, 0);
        create_v0.push(1);
        write_digest(&mut create_v0);
        let create = parse_operation(OP_CREATE, &create_v0, true).unwrap();

        let mut database = Database::empty();
        database.apply(7, create);
        assert_eq!(database.nodes["/ephemeral"].data_length, 5);

        let mut close = Vec::new();
        write_i32(&mut close, 1);
        write_string(&mut close, "/ephemeral");
        write_digest(&mut close);
        let close = parse_operation(OP_CLOSE_SESSION, &close, true).unwrap();
        database.apply(7, close);

        assert!(!database.nodes.contains_key("/ephemeral"));
    }

    #[test]
    fn honors_configured_jute_buffer_limit() {
        let source = TempDir::new().unwrap();
        let version_dir = source.path().join("version-2");
        fs::create_dir(&version_dir).unwrap();
        fs::write(
            version_dir.join("snapshot.1"),
            encode_snapshot(&[("", b"", 0), ("/large", &[0; 32], 0)], Trailer::None),
        )
        .unwrap();

        assert!(scan(source.path(), source.path(), "/", 16).is_err());
        let tree = scan(source.path(), source.path(), "/", 64).unwrap();
        assert_eq!(tree.total_bytes, 32);
    }

    #[test]
    fn rejects_transaction_checksum_corruption() {
        let source = TempDir::new().unwrap();
        let version_dir = source.path().join("version-2");
        fs::create_dir(&version_dir).unwrap();
        fs::write(
            version_dir.join("snapshot.1"),
            encode_snapshot(&[("", b"", 0)], Trailer::None),
        )
        .unwrap();
        let transaction = encode_transaction(1, 2, OP_CREATE, |body| {
            write_create(body, "/created", b"abc", false);
        });
        let mut log = encode_log(&[transaction]);
        log[16] ^= 1;
        fs::write(version_dir.join("log.2"), log).unwrap();

        let error = scan(source.path(), source.path(), "/", DEFAULT_MAX_BUFFER_BYTES).unwrap_err();
        assert!(format!("{error:#}").contains("checksum mismatch"));
    }

    #[test]
    fn rejects_snappy_chunks_with_oversized_declared_output() {
        let mut bytes = XERIAL_HEADER.to_vec();
        let compressed = [0x80, 0x80, 0x80, 0x08];
        bytes.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&compressed);
        let mut reader = XerialSnappyReader::new(Cursor::new(bytes)).unwrap();
        let mut output = Vec::new();

        let error = reader.read_to_end(&mut output).unwrap_err();

        assert!(error.to_string().contains("expands to"));
    }

    #[test]
    fn restores_official_zookeeper_3_4_fixture() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/zookeeper-3.4.14");

        let tree = scan(&source, &source, "/", DEFAULT_MAX_BUFFER_BYTES).unwrap();

        assert_eq!(tree.total_bytes, 5000);
        assert!(contains_node_with_size(&tree, 5000));
    }

    #[derive(Clone, Copy)]
    enum Trailer {
        None,
        DigestAndZxid,
    }

    fn encode_snapshot(nodes: &[(&str, &[u8], i64)], trailer: Trailer) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_i32(&mut bytes, SNAP_MAGIC);
        write_i32(&mut bytes, FORMAT_VERSION);
        write_i64(&mut bytes, -1);
        write_i32(&mut bytes, 0); // sessions
        write_i32(&mut bytes, 0); // ACL cache
        for (path, data, owner) in nodes {
            write_string(&mut bytes, path);
            write_buffer(&mut bytes, data);
            write_i64(&mut bytes, -1);
            write_stat(&mut bytes, *owner);
        }
        write_string(&mut bytes, "/");
        write_seal(&mut bytes);
        if matches!(trailer, Trailer::DigestAndZxid) {
            write_i64(&mut bytes, 2);
            write_i32(&mut bytes, 2);
            write_i64(&mut bytes, 123);
            write_seal(&mut bytes);
            write_i64(&mut bytes, 2);
            write_seal(&mut bytes);
        }
        bytes
    }

    fn write_stat(bytes: &mut Vec<u8>, owner: i64) {
        for _ in 0..4 {
            write_i64(bytes, 0);
        }
        for _ in 0..3 {
            write_i32(bytes, 0);
        }
        write_i64(bytes, owner);
        write_i64(bytes, 0);
    }

    fn write_seal(bytes: &mut Vec<u8>) {
        write_i64(bytes, i64::from(adler32_slice(bytes)));
        write_string(bytes, "/");
    }

    fn encode_log(transactions: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_i32(&mut bytes, LOG_MAGIC);
        write_i32(&mut bytes, FORMAT_VERSION);
        write_i64(&mut bytes, 0);
        for transaction in transactions {
            write_i64(&mut bytes, i64::from(adler32_slice(transaction)));
            write_buffer(&mut bytes, transaction);
            bytes.push(b'B');
        }
        bytes
    }

    fn encode_transaction(
        client_id: i64,
        zxid: i64,
        operation_type: i32,
        write_body: impl FnOnce(&mut Vec<u8>),
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_i64(&mut bytes, client_id);
        write_i32(&mut bytes, 1);
        write_i64(&mut bytes, zxid);
        write_i64(&mut bytes, 0);
        write_i32(&mut bytes, operation_type);
        write_body(&mut bytes);
        bytes
    }

    fn write_create(bytes: &mut Vec<u8>, path: &str, data: &[u8], ephemeral: bool) {
        write_string(bytes, path);
        write_buffer(bytes, data);
        write_i32(bytes, 0); // ACL vector
        bytes.push(u8::from(ephemeral));
        write_i32(bytes, 1);
    }

    fn write_digest(bytes: &mut Vec<u8>) {
        write_i32(bytes, 2);
        write_i64(bytes, 123);
    }

    fn write_i32(bytes: &mut Vec<u8>, value: i32) {
        bytes.extend_from_slice(&value.to_be_bytes());
    }

    fn write_i64(bytes: &mut Vec<u8>, value: i64) {
        bytes.extend_from_slice(&value.to_be_bytes());
    }

    fn write_string(bytes: &mut Vec<u8>, value: &str) {
        write_buffer(bytes, value.as_bytes());
    }

    fn write_buffer(bytes: &mut Vec<u8>, value: &[u8]) {
        write_i32(bytes, value.len() as i32);
        bytes.extend_from_slice(value);
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn xerial_snappy(bytes: &[u8]) -> Vec<u8> {
        let compressed = SnappyEncoder::new().compress_vec(bytes).unwrap();
        let mut output = XERIAL_HEADER.to_vec();
        output.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
        output.extend_from_slice(&compressed);
        output
    }

    fn contains_node_with_size(node: &Node, size: u64) -> bool {
        node.own_bytes == size
            || node
                .children
                .iter()
                .any(|child| contains_node_with_size(child, size))
    }
}
