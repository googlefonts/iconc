//! Filesystem abstraction ([`FileProvider`]) and local disk implementation ([`StdFileProvider`]).

use crate::error::{Error, Result};
use glyphs_reader::{FileReader, Font};
use rayon::prelude::*;
use std::ffi::OsStr;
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
    ///
    /// # Errors
    /// Returns an I/O error if `path` cannot be opened or read.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;

    /// Reads `path` as UTF-8 text.
    ///
    /// # Errors
    /// Returns an I/O error if reading fails or the contents are not valid UTF-8.
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let bytes = self.read(path)?;
        String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Returns `true` if `path` exists and is a directory.
    fn is_dir(&self, path: &Path) -> bool;

    /// Returns `true` if `path` exists and is a regular file.
    fn is_file(&self, path: &Path) -> bool;

    /// Lists direct children of `dir` as sorted full paths, skipping hidden dot-entries.
    ///
    /// # Errors
    /// Returns an I/O error if `dir` cannot be read.
    fn list_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>>;

    /// Writes `contents` to `path`, creating or truncating the file.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::Unsupported`] by default for read-only providers, or an I/O error
    /// if writing fails.
    fn write(&self, _path: &Path, _contents: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "read-only FileProvider",
        ))
    }

    /// Recursively creates `path` and any missing parent directories.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::Unsupported`] by default for read-only providers, or an I/O error
    /// if directory creation fails.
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

/// Bridges [`FileProvider`] to [`glyphs_reader::FileReader`], reading `.glyphspackage` glyph
/// files in parallel via Rayon.
struct FileProviderReader<'a> {
    files: &'a dyn FileProvider,
    root: &'a Path,
}

impl FileProviderReader<'_> {
    fn tag_err(&self, path: &Path, err: io::Error) -> io::Error {
        if path == self.root {
            err
        } else {
            io::Error::new(err.kind(), format!("{}: {err}", path.display()))
        }
    }
}

impl FileReader for FileProviderReader<'_> {
    fn is_dir(&self, path: &Path) -> bool {
        self.files.is_dir(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.files.is_file(path) || self.files.is_dir(path)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.files
            .read_to_string(path)
            .map_err(|e| self.tag_err(path, e))
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        self.files.list_dir(dir).map_err(|e| self.tag_err(dir, e))
    }

    fn read_files(&self, paths: &[PathBuf]) -> io::Result<Vec<(PathBuf, String)>> {
        paths
            .par_iter()
            .map(|p| Ok((p.clone(), self.read_to_string(p)?)))
            .collect()
    }
}

/// Loads a `.glyphspackage` directory or `.glyphs` file into a [`glyphs_reader::Font`] through
/// `files` (supporting both local disks and virtual filesystems).
pub(crate) fn load_glyphs_font_with(path: &Path, files: &dyn FileProvider) -> Result<Font> {
    match path.extension().and_then(OsStr::to_str) {
        Some("glyphspackage") if files.is_dir(path) => {}
        Some("glyphs") if files.is_file(path) => {}
        _ => {
            return Err(Error::InvalidConfig(format!(
                "Source must be an existing .glyphspackage directory or .glyphs file: {}",
                path.display()
            )));
        }
    }
    Font::load_with_reader(path, &FileProviderReader { files, root: path }).map_err(|e| match e {
        glyphs_reader::error::Error::IoError(io_err) => Error::io(path, io_err),
        other => Error::Parse(format!(
            "Failed to parse Glyphs source {}: {other}",
            path.display()
        )),
    })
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

    #[test]
    fn load_glyphs_font_with_reads_glyphspackage_order_and_unlisted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pkg = tmp.path().join("Demo.glyphspackage");
        let glyphs = pkg.join("glyphs");
        std::fs::create_dir_all(&glyphs).expect("mkdir");
        std::fs::write(
            pkg.join("fontinfo.plist"),
            "{\n.formatVersion = 3;\nfamilyName = Demo;\nfontMaster = ({ id = m01; });\nunitsPerEm = 1000;\ndesignerURL = https://example.com;\n}\n",
        )
        .expect("fontinfo");
        std::fs::write(pkg.join("order.plist"), "(\nsecond,\nfirst\n)").expect("order");
        let glyph = |name: &str| {
            format!("{{\nglyphname = {name};\nlayers = ({{ layerId = m01; width = 1000; }});\n}}")
        };
        std::fs::write(glyphs.join("first.glyph"), glyph("first")).expect("g1");
        std::fs::write(glyphs.join("second.glyph"), glyph("second")).expect("g2");
        std::fs::write(glyphs.join("extra.glyph"), glyph("extra")).expect("g3");

        let font = load_glyphs_font_with(&pkg, &StdFileProvider).expect("load package");
        let order: Vec<&str> = font.glyph_order.iter().map(|s| s.as_str()).collect();
        assert_eq!(order, ["second", "first", "extra"]);
        assert_eq!(
            font.all_names.get("designerURL").map(Vec::as_slice),
            Some([("dflt".to_owned(), "https://example.com".to_owned())].as_slice()),
        );
    }
}
