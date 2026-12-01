//! Small filesystem helpers shared by the metadata store and Claude runs.

use std::io::Write as _;
use std::path::Path;

use tempfile::NamedTempFile;

use crate::error::{Error, Result};

/// Atomically replace `path` with `body`: write a `NamedTempFile` in `dir`
/// (which must exist and be on the same filesystem), `sync_all`, then
/// `persist` it over `path`.
pub fn write_atomic(dir: &Path, path: &Path, body: &[u8]) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(dir).map_err(|e| Error::io(dir, e))?;
    tmp.write_all(body)
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(|e| Error::io(tmp.path(), e))?;
    tmp.persist(path).map_err(|e| Error::io(path, e.error))?;
    Ok(())
}
