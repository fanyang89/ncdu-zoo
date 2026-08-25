use std::io::{self, Read};

use anyhow::{Context, Result, anyhow, bail};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_buffer_bytes: usize,
    pub max_collection_items: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_buffer_bytes: 16 * 1024 * 1024,
            max_collection_items: 16 * 1024 * 1024,
        }
    }
}

pub struct Reader<R> {
    inner: R,
    limits: Limits,
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R) -> Self {
        Self::with_limits(inner, Limits::default())
    }

    pub fn with_limits(inner: R, limits: Limits) -> Self {
        Self { inner, limits }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        let mut bytes = [0; 1];
        self.inner.read_exact(&mut bytes)?;
        Ok(bytes[0])
    }

    pub fn read_bool(&mut self) -> Result<bool> {
        Ok(self.read_u8()? != 0)
    }

    pub fn read_i32(&mut self) -> Result<i32> {
        let mut bytes = [0; 4];
        self.inner.read_exact(&mut bytes)?;
        Ok(i32::from_be_bytes(bytes))
    }

    pub fn read_i64(&mut self) -> Result<i64> {
        let mut bytes = [0; 8];
        self.inner.read_exact(&mut bytes)?;
        Ok(i64::from_be_bytes(bytes))
    }

    pub fn read_string(&mut self) -> Result<Option<String>> {
        let Some(bytes) = self.read_buffer()? else {
            return Ok(None);
        };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|error| anyhow!(error).context("Jute string is not valid UTF-8"))
    }

    pub fn read_buffer(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(length) = self.read_length(self.limits.max_buffer_bytes, "buffer")? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .context("failed to allocate Jute buffer")?;
        bytes.resize(length, 0);
        self.inner.read_exact(&mut bytes)?;
        Ok(Some(bytes))
    }

    pub fn skip_buffer(&mut self) -> Result<Option<usize>> {
        let Some(length) = self.read_length(self.limits.max_buffer_bytes, "buffer")? else {
            return Ok(None);
        };
        skip_exact(&mut self.inner, length)?;
        Ok(Some(length))
    }

    pub fn read_vector_len(&mut self) -> Result<Option<usize>> {
        self.read_length(self.limits.max_collection_items, "vector")
    }

    pub fn read_map_len(&mut self) -> Result<usize> {
        self.read_required_length(self.limits.max_collection_items, "map")
    }

    pub fn read_count(&mut self, kind: &str) -> Result<usize> {
        self.read_required_length(self.limits.max_collection_items, kind)
    }

    fn read_required_length(&mut self, maximum: usize, kind: &str) -> Result<usize> {
        self.read_length(maximum, kind)?
            .ok_or_else(|| anyhow!("Jute {kind} cannot be null"))
    }

    fn read_length(&mut self, maximum: usize, kind: &str) -> Result<Option<usize>> {
        let length = self.read_i32()?;
        if length == -1 {
            return Ok(None);
        }
        if length < 0 {
            bail!("invalid Jute {kind} length: {length}");
        }
        let length = usize::try_from(length).context("Jute length does not fit usize")?;
        if length > maximum {
            bail!("Jute {kind} length {length} exceeds limit {maximum}");
        }
        Ok(Some(length))
    }
}

fn skip_exact(reader: &mut impl Read, mut length: usize) -> io::Result<()> {
    let mut buffer = [0; 8192];
    while length > 0 {
        let chunk = length.min(buffer.len());
        reader.read_exact(&mut buffer[..chunk])?;
        length -= chunk;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn reads_jute_primitives_and_values() {
        let bytes = [
            1, // bool
            0, 0, 0, 42, // int
            0, 0, 0, 0, 0, 0, 0, 43, // long
            0, 0, 0, 3, b'f', b'o', b'o', // string
            0xff, 0xff, 0xff, 0xff, // null buffer
            0, 0, 0, 2, // vector length
        ];
        let mut reader = Reader::new(Cursor::new(bytes));

        assert!(reader.read_bool().unwrap());
        assert_eq!(reader.read_i32().unwrap(), 42);
        assert_eq!(reader.read_i64().unwrap(), 43);
        assert_eq!(reader.read_string().unwrap().as_deref(), Some("foo"));
        assert_eq!(reader.read_buffer().unwrap(), None);
        assert_eq!(reader.read_vector_len().unwrap(), Some(2));
        assert_eq!(reader.into_inner().position(), bytes.len() as u64);
    }

    #[test]
    fn skips_buffers_without_allocating_them() {
        let bytes = [0, 0, 0, 4, 1, 2, 3, 4, 9];
        let mut reader = Reader::new(Cursor::new(bytes));

        assert_eq!(reader.skip_buffer().unwrap(), Some(4));
        assert_eq!(reader.read_u8().unwrap(), 9);
    }

    #[test]
    fn rejects_lengths_over_the_configured_limit() {
        let limits = Limits {
            max_buffer_bytes: 3,
            max_collection_items: 3,
        };
        let mut reader = Reader::with_limits(Cursor::new([0, 0, 0, 4]), limits);

        assert!(reader.read_buffer().is_err());
    }

    #[test]
    fn reads_map_lengths() {
        let mut reader = Reader::new(Cursor::new([0, 0, 0, 2]));
        assert_eq!(reader.read_map_len().unwrap(), 2);
    }
}
