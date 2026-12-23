//! File access.

use glyphs_reader::FileReader;
use rayon::prelude::*;
use std::io;
use std::path::{Path, PathBuf};

/// Adds file names to the errors of a [`FileReader`], and reads the thousands of files of a
/// `.glyphspackage` in parallel.
pub(crate) struct Files<'a>(pub &'a (dyn FileReader + Sync));

impl FileReader for Files<'_> {
    fn is_dir(&self, path: &Path) -> bool {
        self.0.is_dir(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.0.exists(path)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.0.read_to_string(path).map_err(at(path))
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        self.0.read_dir(dir).map_err(at(dir))
    }

    fn read_files(&self, paths: &[PathBuf]) -> io::Result<Vec<(PathBuf, String)>> {
        paths
            .par_iter()
            .map(|path| Ok((path.clone(), self.read_to_string(path)?)))
            .collect()
    }
}

/// Names the file that an I/O error happened on.
pub(crate) fn at(path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}
