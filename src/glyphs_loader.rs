//! Loads `.glyphspackage` directories and `.glyphs` files into [`glyphs_reader::Font`] through
//! [`FileProvider`] (supporting both local disks and virtual filesystems).

use crate::error::{Error, Result};
use crate::fileio::FileProvider;
use glyphs_reader::{FileReader, Font};
use rayon::prelude::*;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

/// Adapter exposing a [`FileProvider`] as a [`glyphs_reader::FileReader`] with parallel `.glyph`
/// loading via `rayon`.
struct FileProviderReader<'a>(&'a dyn FileProvider);

impl FileReader for FileProviderReader<'_> {
    fn is_dir(&self, path: &Path) -> bool {
        self.0.is_dir(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.0.is_file(path) || self.0.is_dir(path)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.0.read_to_string(path)
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        self.0.list_dir(dir)
    }

    fn read_files(&self, paths: &[PathBuf]) -> io::Result<Vec<(PathBuf, String)>> {
        paths
            .par_iter()
            .map(|p| Ok((p.clone(), self.0.read_to_string(p)?)))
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
    Font::load_with_reader(path, &FileProviderReader(files)).map_err(|e| match e {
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
    use crate::fileio::StdFileProvider;

    #[test]
    fn test_load_glyphspackage_respects_order_and_tiebreak() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pkg = tmp.path().join("Demo.glyphspackage");
        let glyphs = pkg.join("glyphs");
        std::fs::create_dir_all(&glyphs).expect("mkdir");
        std::fs::write(
            pkg.join("fontinfo.plist"),
            r#"{
.formatVersion = 3;
familyName = Demo;
fontMaster = ({ id = "M0"; name = Regular; });
unitsPerEm = 1000;
} // outer }
"#,
        )
        .expect("fontinfo");
        std::fs::write(pkg.join("order.plist"), "(\nsecond,\nfirst,\nsecond\n)").expect("order");
        std::fs::write(glyphs.join("first.glyph"), "{\nglyphname = first;\n}").expect("g1");
        std::fs::write(glyphs.join("second.glyph"), "{\nglyphname = second;\n}").expect("g2");
        std::fs::write(glyphs.join("z_extra.glyph"), "{\nglyphname = z_extra;\n}").expect("g3");
        std::fs::write(glyphs.join("a_extra.glyph"), "{\nglyphname = a_extra;\n}").expect("g4");

        let font = load_glyphs_font_with(&pkg, &StdFileProvider).expect("load package");
        let order: Vec<&str> = font.glyph_order.iter().map(|s| s.as_str()).collect();
        assert_eq!(order, vec!["second", "first", "a_extra", "z_extra"]);
    }
}
