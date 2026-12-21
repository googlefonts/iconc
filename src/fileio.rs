//! Filesystem abstraction ([`FileProvider`]) and local disk implementation ([`StdFileProvider`]).

use std::io;
use std::path::{Path, PathBuf};

/// Filesystem abstraction for reading sources/configs and writing compiled fonts.
///
/// Implementations must be `Send + Sync` because `.glyphspackage` glyph files are read
/// concurrently across worker threads (config loading is sequential, and there is no separate
/// verification step).
///
/// Write methods (`write`, `create_dir_all`) default to returning [`io::ErrorKind::Unsupported`]
/// so read-only / in-memory streaming providers only need to implement the four read operations.
pub trait FileProvider: Send + Sync {
    /// Reads the full byte contents of `path`.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;

    /// Reads `path` as UTF-8 text.
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let bytes = self.read(path)?;
        String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Returns `true` if `path` exists and is a directory.
    fn is_dir(&self, path: &Path) -> bool;

    /// Returns `true` if `path` exists and is a regular file.
    fn is_file(&self, path: &Path) -> bool;

    /// Lists direct children of `dir` as sorted full paths, skipping hidden dot-entries.
    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>>;

    /// Writes `contents` to `path`, creating or truncating the file.
    fn write(&self, _path: &Path, _contents: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "read-only FileProvider",
        ))
    }

    /// Recursively creates `path` and any missing parent directories.
    fn create_dir_all(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "read-only FileProvider",
        ))
    }
}

/// Default [`FileProvider`] backed by [`std::fs`].
#[derive(Clone, Copy, Debug, Default)]
pub struct StdFileProvider;

impl FileProvider for StdFileProvider {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn write(&self, path: &Path, contents: &[u8]) -> io::Result<()> {
        std::fs::write(path, contents)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(|res| match res {
                Ok(entry) if entry.file_name().as_encoded_bytes().starts_with(b".") => None,
                Ok(entry) => Some(Ok(entry.path())),
                Err(err) => Some(Err(err)),
            })
            .collect::<io::Result<_>>()?;
        entries.sort_unstable();
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_dir_sorts_entries_and_skips_hidden_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        StdFileProvider
            .write(&dir.path().join("z.glyph"), b"z")
            .expect("write z");
        StdFileProvider
            .write(&dir.path().join("a.glyph"), b"a")
            .expect("write a");
        StdFileProvider
            .write(&dir.path().join(".hidden"), b"h")
            .expect("write hidden");

        let listed = StdFileProvider.list_dir(dir.path()).expect("list_dir");
        let names: Vec<_> = listed
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(names, vec!["a.glyph", "z.glyph"]);
    }
}
