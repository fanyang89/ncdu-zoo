use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    path::Path,
    rc::Rc,
};

#[cfg(unix)]
use std::{io, os::fd::AsRawFd};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use rusty_leveldb::{Cmp, DB, DefaultCmp, LdbIterator, Options};
use tempfile::{Builder, TempDir};

use crate::model::Node;

pub trait PrefixStrategy {
    fn segments<'a>(&self, key: &'a [u8]) -> Vec<&'a [u8]>;
}

pub struct DelimiterStrategy {
    delimiter: Vec<u8>,
}

impl DelimiterStrategy {
    pub fn new(delimiter: Vec<u8>) -> Result<Self> {
        if delimiter.is_empty() {
            bail!("delimiter must not be empty");
        }
        Ok(Self { delimiter })
    }
}

impl PrefixStrategy for DelimiterStrategy {
    fn segments<'a>(&self, key: &'a [u8]) -> Vec<&'a [u8]> {
        if key.is_empty() {
            return vec![];
        }

        let mut segments = Vec::new();
        let mut start = 0;
        while let Some(offset) = key[start..]
            .windows(self.delimiter.len())
            .position(|window| window == self.delimiter)
        {
            let end = start + offset;
            segments.push(&key[start..end]);
            start = end + self.delimiter.len();
        }
        segments.push(&key[start..]);
        segments
    }
}

pub struct FixedBytesStrategy {
    width: usize,
}

impl FixedBytesStrategy {
    pub fn new(width: usize) -> Result<Self> {
        if width == 0 {
            bail!("prefix bytes must be greater than zero");
        }
        Ok(Self { width })
    }
}

impl PrefixStrategy for FixedBytesStrategy {
    fn segments<'a>(&self, key: &'a [u8]) -> Vec<&'a [u8]> {
        key.chunks(self.width).collect()
    }
}

pub fn comparator_name(name: Option<&str>) -> Result<Option<&'static str>> {
    let Some(name) = name else {
        return Ok(None);
    };
    validate_comparator_name(name)?;
    Ok(Some(Box::leak(name.to_owned().into_boxed_str())))
}

pub fn validate_comparator_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("comparator name must not be empty");
    }
    if name.contains('\0') {
        bail!("comparator name must not contain NUL");
    }
    Ok(())
}

pub fn scan(
    source: &Path,
    strategy: &dyn PrefixStrategy,
    comparator_name: Option<&'static str>,
) -> Result<Node> {
    let source = source
        .canonicalize()
        .with_context(|| format!("failed to resolve LevelDB path {}", source.display()))?;
    if !source.is_dir() {
        bail!("LevelDB path is not a directory: {}", source.display());
    }

    let _source_lock = SourceLock::acquire(&source)?;
    let shadow = create_shadow(&source)?;
    scan_shadow(shadow, strategy, comparator_name)
}

fn scan_shadow(
    shadow: TempDir,
    strategy: &dyn PrefixStrategy,
    comparator_name: Option<&'static str>,
) -> Result<Node> {
    let configured_comparator = comparator_name.unwrap_or("leveldb.BytewiseComparator");
    let stored_comparator = read_comparator_name(shadow.path())?;
    if stored_comparator != configured_comparator {
        bail!(
            "LevelDB comparator mismatch: database uses {stored_comparator:?}, configured \
             {configured_comparator:?}; pass --comparator-name only when its behavior is bytewise"
        );
    }

    let mut options = Options {
        create_if_missing: false,
        ..Options::default()
    };
    if let Some(name) = comparator_name {
        options.cmp = Rc::new(Box::new(NamedBytewiseComparator { name }));
    }

    let mut db = DB::open(shadow.path(), options).map_err(anyhow::Error::msg)?;
    let mut iter = db.new_iter().map_err(anyhow::Error::msg)?;
    let mut trie = TrieNode::default();
    while iter.advance() {
        let (key, value) = iter
            .current()
            .expect("LevelDB iterator is valid after advance");
        trie.insert(strategy.segments(&key), value.len() as u64);
    }
    drop(iter);
    drop(db);

    Ok(trie.into_node("LevelDB".to_owned(), "/".to_owned()))
}

struct SourceLock(File);

impl SourceLock {
    fn acquire(source: &Path) -> Result<Self> {
        let lock_path = source.join("LOCK");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("failed to open LevelDB lock {}", lock_path.display()))?;
        try_lock_leveldb(&lock).with_context(|| {
            format!(
                "LevelDB is in use; stop its owner before scanning {}",
                source.display()
            )
        })?;
        if let Err(error) = FileExt::try_lock_exclusive(&lock) {
            unlock_leveldb(&lock);
            return Err(error).with_context(|| {
                format!(
                    "LevelDB is in use; stop its owner before scanning {}",
                    source.display()
                )
            });
        }
        Ok(Self(lock))
    }
}

impl Drop for SourceLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
        unlock_leveldb(&self.0);
    }
}

#[cfg(unix)]
fn try_lock_leveldb(file: &File) -> io::Result<()> {
    let lock = libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(unix))]
fn try_lock_leveldb(_file: &File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn unlock_leveldb(file: &File) {
    let lock = libc::flock {
        l_type: libc::F_UNLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock);
    }
}

#[cfg(not(unix))]
fn unlock_leveldb(_file: &File) {}

fn create_shadow(source: &Path) -> Result<TempDir> {
    let shadow = source
        .parent()
        .and_then(|parent| {
            Builder::new()
                .prefix(".ncdu-kv-leveldb-")
                .tempdir_in(parent)
                .ok()
        })
        .map(Ok)
        .unwrap_or_else(|| Builder::new().prefix("ncdu-kv-leveldb-").tempdir())?;

    for entry in fs::read_dir(source)
        .with_context(|| format!("failed to list LevelDB directory {}", source.display()))?
    {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_file() && !file_type.is_symlink() {
            continue;
        }
        if file_type.is_symlink() && !fs::metadata(entry.path())?.is_file() {
            bail!(
                "LevelDB symlink does not point to a regular file: {}",
                entry.path().display()
            );
        }
        let name = entry.file_name();
        if name == "LOCK" || name == "LOG" || name == "LOG.old" {
            continue;
        }
        let from = entry.path();
        let to = shadow.path().join(&name);
        fs::copy(&from, &to)
            .with_context(|| format!("failed to copy LevelDB file {} to shadow", from.display()))?;
    }
    Ok(shadow)
}

fn read_comparator_name(db_path: &Path) -> Result<String> {
    let current_path = db_path.join("CURRENT");
    let current = fs::read_to_string(&current_path)
        .with_context(|| format!("failed to read {}", current_path.display()))?;
    let manifest_name = current
        .strip_suffix('\n')
        .context("LevelDB CURRENT file does not end with a newline")?;
    if manifest_name.is_empty()
        || Path::new(manifest_name)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(manifest_name)
    {
        bail!("invalid LevelDB CURRENT manifest name: {manifest_name:?}");
    }
    let manifest_path = db_path.join(manifest_name);
    let manifest = fs::read(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;

    let mut comparator_name = None;
    for record in manifest_records(&manifest)? {
        for name in comparators_from_version_edit(&record)? {
            if let Some(existing) = comparator_name.as_deref()
                && existing != name
            {
                bail!(
                    "LevelDB manifest declares conflicting comparators {existing:?} and {name:?}"
                );
            }
            comparator_name = Some(name);
        }
    }
    comparator_name.with_context(|| {
        format!(
            "LevelDB manifest {} does not declare a comparator",
            manifest_path.display()
        )
    })
}

fn manifest_records(manifest: &[u8]) -> Result<Vec<Vec<u8>>> {
    const BLOCK_SIZE: usize = 32 * 1024;
    const HEADER_SIZE: usize = 7;
    const FULL: u8 = 1;
    const FIRST: u8 = 2;
    const MIDDLE: u8 = 3;
    const LAST: u8 = 4;

    let mut records = Vec::new();
    let mut fragmented: Option<Vec<u8>> = None;
    let mut offset = 0;
    while offset < manifest.len() {
        let remaining_in_block = BLOCK_SIZE - offset % BLOCK_SIZE;
        if remaining_in_block < HEADER_SIZE {
            offset = (offset + remaining_in_block).min(manifest.len());
            continue;
        }
        if manifest.len() - offset < HEADER_SIZE {
            break;
        }

        let stored_crc = u32::from_le_bytes([
            manifest[offset],
            manifest[offset + 1],
            manifest[offset + 2],
            manifest[offset + 3],
        ]);
        let length = u16::from_le_bytes([manifest[offset + 4], manifest[offset + 5]]) as usize;
        let record_type = manifest[offset + 6];
        offset += HEADER_SIZE;
        if length == 0 && record_type == 0 {
            offset += remaining_in_block - HEADER_SIZE;
            continue;
        }
        if length > remaining_in_block - HEADER_SIZE {
            bail!("corrupt LevelDB manifest record length");
        }
        if length > manifest.len() - offset {
            break;
        }
        let payload = &manifest[offset..offset + length];
        offset += length;
        let crc = crc32c::crc32c_append(crc32c::crc32c(&[record_type]), payload);
        if unmask_crc(stored_crc) != crc {
            bail!("invalid LevelDB manifest record checksum");
        }

        match record_type {
            FULL => {
                if fragmented.take().is_some_and(|record| !record.is_empty()) {
                    bail!("corrupt LevelDB manifest fragment sequence");
                }
                records.push(payload.to_vec());
            }
            FIRST => {
                if fragmented
                    .replace(payload.to_vec())
                    .is_some_and(|record| !record.is_empty())
                {
                    bail!("corrupt LevelDB manifest fragment sequence");
                }
            }
            MIDDLE => {
                fragmented
                    .as_mut()
                    .context("corrupt LevelDB manifest fragment sequence")?
                    .extend_from_slice(payload);
            }
            LAST => {
                let mut record = fragmented
                    .take()
                    .context("corrupt LevelDB manifest fragment sequence")?;
                record.extend_from_slice(payload);
                records.push(record);
            }
            _ => bail!("unknown LevelDB manifest record type {record_type}"),
        }
    }
    Ok(records)
}

fn comparators_from_version_edit(mut record: &[u8]) -> Result<Vec<String>> {
    let mut comparators = Vec::new();
    while !record.is_empty() {
        let tag = take_varint(&mut record).context("invalid LevelDB version edit tag")?;
        match tag {
            1 => {
                let name =
                    take_length_prefixed(&mut record).context("invalid LevelDB comparator name")?;
                comparators.push(
                    std::str::from_utf8(name)
                        .context("LevelDB comparator name is not UTF-8")?
                        .to_owned(),
                );
            }
            2 | 3 | 4 | 9 => {
                take_varint(&mut record).context("invalid LevelDB version edit number")?;
            }
            5 => {
                let level = take_varint(&mut record).context("invalid LevelDB compaction level")?;
                validate_level(level)?;
                let key =
                    take_length_prefixed(&mut record).context("invalid LevelDB compaction key")?;
                validate_internal_key(key)?;
            }
            6 => {
                let level =
                    take_varint(&mut record).context("invalid LevelDB deleted-file level")?;
                validate_level(level)?;
                take_varint(&mut record).context("invalid LevelDB deleted-file number")?;
            }
            7 => {
                let level = take_varint(&mut record).context("invalid LevelDB new-file level")?;
                validate_level(level)?;
                take_varint(&mut record).context("invalid LevelDB new-file number")?;
                take_varint(&mut record).context("invalid LevelDB new-file size")?;
                let smallest = take_length_prefixed(&mut record)
                    .context("invalid LevelDB new-file smallest key")?;
                validate_internal_key(smallest)?;
                let largest = take_length_prefixed(&mut record)
                    .context("invalid LevelDB new-file largest key")?;
                validate_internal_key(largest)?;
            }
            _ => bail!("unknown LevelDB version edit tag {tag}"),
        }
    }
    Ok(comparators)
}

fn take_varint(input: &mut &[u8]) -> Option<u64> {
    let (value, consumed) = read_varint(input)?;
    *input = &input[consumed..];
    Some(value)
}

fn take_length_prefixed<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = usize::try_from(take_varint(input)?).ok()?;
    if length > input.len() {
        return None;
    }
    let (value, remaining) = input.split_at(length);
    *input = remaining;
    Some(value)
}

fn validate_level(level: u64) -> Result<()> {
    if level >= 7 {
        bail!("invalid LevelDB level {level}");
    }
    Ok(())
}

fn validate_internal_key(key: &[u8]) -> Result<()> {
    if key.len() < 8 {
        bail!("invalid LevelDB internal key");
    }
    let tag = u64::from_le_bytes(key[key.len() - 8..].try_into().expect("eight-byte tag"));
    if tag & 0xff > 1 {
        bail!("invalid LevelDB internal key value type");
    }
    Ok(())
}

fn read_varint(input: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0_u64;
    for (index, byte) in input.iter().copied().take(10).enumerate() {
        if index == 9 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

fn unmask_crc(masked: u32) -> u32 {
    const MASK_DELTA: u32 = 0xa282ead8;
    masked.wrapping_sub(MASK_DELTA).rotate_left(15)
}

struct NamedBytewiseComparator {
    name: &'static str,
}

impl Cmp for NamedBytewiseComparator {
    fn cmp(&self, a: &[u8], b: &[u8]) -> Ordering {
        Cmp::cmp(&DefaultCmp, a, b)
    }

    fn find_shortest_sep(&self, from: &[u8], to: &[u8]) -> Vec<u8> {
        Cmp::find_shortest_sep(&DefaultCmp, from, to)
    }

    fn find_short_succ(&self, key: &[u8]) -> Vec<u8> {
        Cmp::find_short_succ(&DefaultCmp, key)
    }

    fn id(&self) -> &'static str {
        self.name
    }
}

#[derive(Default)]
struct TrieNode {
    own_bytes: u64,
    own_items: u64,
    children: BTreeMap<Vec<u8>, TrieNode>,
}

impl TrieNode {
    fn insert(&mut self, segments: Vec<&[u8]>, value_bytes: u64) {
        let mut node = self;
        for segment in segments {
            node = node.children.entry(segment.to_vec()).or_default();
        }
        node.own_bytes += value_bytes;
        node.own_items += 1;
    }

    fn into_node(self, name: String, path: String) -> Node {
        let own_bytes = self.own_bytes;
        let own_items = self.own_items;
        let mut children = self
            .children
            .into_iter()
            .map(|(segment, child)| {
                let name = display_bytes(&segment);
                let child_path = if path == "/" {
                    format!("/{name}")
                } else {
                    format!("{path}/{name}")
                };
                child.into_node(name, child_path)
            })
            .collect::<Vec<_>>();
        children.sort_by(|a, b| {
            b.total_bytes
                .cmp(&a.total_bytes)
                .then_with(|| a.name.cmp(&b.name))
        });

        Node {
            name,
            path,
            own_bytes,
            total_bytes: own_bytes + children.iter().map(|child| child.total_bytes).sum::<u64>(),
            total_items: own_items + children.iter().map(|child| child.total_items).sum::<u64>(),
            unreadable_items: 0,
            children,
        }
    }
}

fn display_bytes(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        let mut output = String::from("\"");
        for character in text.chars() {
            match character {
                '"' => output.push_str("\\\""),
                '\\' => output.push_str("\\\\"),
                character if character.is_control() => output.extend(character.escape_default()),
                character => output.push(character),
            }
        }
        output.push('"');
        return output;
    }

    let mut output = String::from("0x");
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_db(path: &Path, comparator_name: Option<&'static str>) {
        let mut options = Options {
            write_buffer_size: 1,
            ..Options::default()
        };
        if let Some(name) = comparator_name {
            options.cmp = Rc::new(Box::new(NamedBytewiseComparator { name }));
        }
        let mut db = DB::open(path, options).unwrap();
        db.put(b"service/a", b"0123456789").unwrap();
        db.put(b"service/a/one", b"12345").unwrap();
        db.put(&[0xff, 0x01], b"xyz").unwrap();
        db.close().unwrap();
    }

    fn directory_contents(path: &Path) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
        fs::read_dir(path)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect()
    }

    fn physical_manifest_record(record_type: u8, payload: &[u8]) -> Vec<u8> {
        const MASK_DELTA: u32 = 0xa282ead8;
        let crc = crc32c::crc32c_append(crc32c::crc32c(&[record_type]), payload);
        let masked_crc = crc.rotate_right(15).wrapping_add(MASK_DELTA);
        let mut record = masked_crc.to_le_bytes().to_vec();
        record.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        record.push(record_type);
        record.extend_from_slice(payload);
        record
    }

    #[test]
    fn splits_delimited_keys_and_preserves_empty_segments() {
        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        assert_eq!(strategy.segments(b"a/b/c"), vec![b"a", b"b", b"c"]);
        assert_eq!(
            strategy.segments(b"/a//b"),
            vec![b"".as_slice(), b"a", b"", b"b"]
        );
        assert!(strategy.segments(b"").is_empty());
    }

    #[test]
    fn splits_fixed_width_binary_keys() {
        let strategy = FixedBytesStrategy::new(2).unwrap();
        assert_eq!(
            strategy.segments(&[1, 2, 3, 4, 5]),
            vec![&[1, 2][..], &[3, 4], &[5]]
        );
    }

    #[test]
    fn aggregates_value_bytes_and_entries() {
        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        let mut trie = TrieNode::default();
        trie.insert(strategy.segments(b"service/a"), 10);
        trie.insert(strategy.segments(b"service/a/one"), 20);
        trie.insert(strategy.segments(b"service/b"), 5);
        let root = trie.into_node("LevelDB".to_owned(), "/".to_owned());

        assert_eq!(root.total_bytes, 35);
        assert_eq!(root.total_items, 3);
        assert_eq!(root.children[0].name, "\"service\"");
        assert_eq!(root.children[0].children[0].name, "\"a\"");
        assert_eq!(root.children[0].children[0].own_bytes, 10);
        assert_eq!(root.children[0].children[0].total_bytes, 30);
        assert_eq!(root.children[0].children[0].total_items, 2);
    }

    #[test]
    fn formats_binary_and_utf8_segments() {
        assert_eq!(display_bytes(b"hello"), "\"hello\"");
        assert_eq!(display_bytes("中文".as_bytes()), "\"中文\"");
        assert_eq!(display_bytes(&[0xff, 0x00]), "0xff00");
        assert_eq!(display_bytes(b""), "\"\"");
        assert_ne!(display_bytes(b""), display_bytes(b"<empty>"));
        assert_ne!(
            display_bytes(b"a/b"),
            format!("{}/{}", display_bytes(b"a"), display_bytes(b"b"))
        );
    }

    #[test]
    fn validates_comparator_names() {
        assert!(comparator_name(None).unwrap().is_none());
        assert!(comparator_name(Some("")).is_err());
        assert!(comparator_name(Some("bad\0name")).is_err());
        assert_eq!(
            comparator_name(Some("custom.Bytewise")).unwrap(),
            Some("custom.Bytewise")
        );
    }

    #[test]
    fn scans_database_without_modifying_source() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db");
        create_db(&db_path, None);
        let before = directory_contents(&db_path);
        assert!(before.keys().any(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "ldb")
        }));

        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        let root = scan(&db_path, &strategy, None).unwrap();

        assert_eq!(root.total_bytes, 18);
        assert_eq!(root.total_items, 3);
        assert_eq!(directory_contents(&db_path), before);
    }

    #[test]
    fn supports_named_bytewise_comparator() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db");
        let name = comparator_name(Some("example.NamedBytewise")).unwrap();
        create_db(&db_path, name);
        let strategy = FixedBytesStrategy::new(2).unwrap();

        assert!(scan(&db_path, &strategy, None).is_err());
        let root = scan(&db_path, &strategy, name).unwrap();
        assert_eq!(root.total_bytes, 18);
        assert_eq!(root.total_items, 3);
    }

    #[test]
    fn rejects_database_held_by_another_owner() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db");
        create_db(&db_path, None);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(db_path.join("LOCK"))
            .unwrap();
        FileExt::try_lock_exclusive(&lock).unwrap();

        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        let error = scan(&db_path, &strategy, None).unwrap_err();
        assert!(error.to_string().contains("in use"));
    }

    #[test]
    fn finds_comparator_after_other_version_edit_fields() {
        let record = [2, 7, 1, 3, b'c', b'm', b'p'];
        assert_eq!(comparators_from_version_edit(&record).unwrap(), vec!["cmp"]);
    }

    #[test]
    fn rejects_corrupt_manifest_checksum() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db");
        create_db(&db_path, None);
        let current = fs::read_to_string(db_path.join("CURRENT")).unwrap();
        let manifest_path = db_path.join(current.trim());
        let mut manifest = fs::read(&manifest_path).unwrap();
        manifest[7] ^= 1;
        fs::write(manifest_path, manifest).unwrap();

        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        let error = scan(&db_path, &strategy, None).unwrap_err();
        assert!(error.to_string().contains("checksum"));
    }

    #[test]
    fn ignores_incomplete_manifest_tail() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db");
        create_db(&db_path, None);
        let current = fs::read_to_string(db_path.join("CURRENT")).unwrap();
        let manifest_path = db_path.join(current.trim());
        let mut manifest = OpenOptions::new().append(true).open(manifest_path).unwrap();
        manifest.write_all(&[0, 0, 0, 0, 10, 0, 1, 1, 2]).unwrap();

        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        let root = scan(&db_path, &strategy, None).unwrap();
        assert_eq!(root.total_items, 3);
    }

    #[test]
    fn rejects_out_of_range_manifest_level() {
        assert!(comparators_from_version_edit(&[6, 7, 1]).is_err());
    }

    #[test]
    fn accepts_empty_first_manifest_fragment() {
        let mut manifest = physical_manifest_record(2, b"");
        manifest.extend(physical_manifest_record(1, b"record"));
        assert_eq!(manifest_records(&manifest).unwrap(), vec![b"record"]);
    }

    #[cfg(unix)]
    #[test]
    fn follows_database_file_symlinks_into_shadow() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db");
        create_db(&db_path, None);
        fs::rename(db_path.join("CURRENT"), db_path.join("CURRENT.real")).unwrap();
        symlink("CURRENT.real", db_path.join("CURRENT")).unwrap();

        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        let root = scan(&db_path, &strategy, None).unwrap();
        assert_eq!(root.total_items, 3);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_to_non_regular_files() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("db");
        create_db(&db_path, None);
        symlink(temp.path(), db_path.join("not-a-file")).unwrap();

        let strategy = DelimiterStrategy::new(b"/".to_vec()).unwrap();
        let error = scan(&db_path, &strategy, None).unwrap_err();
        assert!(error.to_string().contains("regular file"));
    }
}
