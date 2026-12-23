//! Codepoints files.

use crate::{Error, Result};
use std::collections::HashMap;
use std::path::Path;

/// Codepoints of each icon name.
pub type CodepointMap = HashMap<String, Vec<char>>;

/// Parses the text of a codepoints file; the path is there for error messages.
pub type CodepointsParser = dyn Fn(&str, &Path) -> Result<CodepointMap>;

/// Parses a `.nam` namelist: one `0xE88A home` per line, with `#` and `%%` comments.
///
/// # Errors
/// Fails on a line without a name, or whose codepoint is not a hexadecimal Unicode scalar value.
pub fn parse_nam(text: &str, path: &Path) -> Result<CodepointMap> {
    let mut map = CodepointMap::new();
    for (index, line) in text.lines().enumerate() {
        let entry = line.split('#').next().unwrap_or_default();
        let entry = entry.split("%%").next().unwrap_or_default();
        let mut words = entry.split_whitespace();
        let Some(code) = words.next() else {
            continue;
        };
        let hex = code
            .strip_prefix("0x")
            .or_else(|| code.strip_prefix("0X"))
            .or_else(|| code.strip_prefix("U+"))
            .or_else(|| code.strip_prefix("u+"))
            .unwrap_or(code);
        let codepoint = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
        let (Some(codepoint), Some(name)) = (codepoint, words.next()) else {
            return Err(Error::InvalidConfig(format!(
                "{}:{}: expected '<codepoint> <name>', got '{line}'",
                path.display(),
                index + 1
            )));
        };
        map.entry(name.to_owned()).or_default().push(codepoint);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comments_prefixes_and_repeated_names() {
        let text = "\
%% header
# comment
0xE88A home
0XE950 star
U+E951 10k # inline
u+E952 percent%icon %% trailing
E9B2 home

";
        let map = parse_nam(text, Path::new("icons.nam")).unwrap();
        assert_eq!(map["home"], ['\u{E88A}', '\u{E9B2}']);
        assert_eq!(map["star"], ['\u{E950}']);
        assert_eq!(map["10k"], ['\u{E951}']);
        assert_eq!(map["percent%icon"], ['\u{E952}']);
        assert_eq!(map.len(), 4);
    }

    #[test]
    fn rejects_incomplete_lines_and_invalid_codepoints() {
        for bad in ["0xE88A", "home", "xyz home", "0xD800 home", "0x110000 home"] {
            let error = parse_nam(bad, Path::new("icons.nam")).unwrap_err();
            assert!(error.to_string().starts_with("icons.nam:1:"), "{error}");
        }
    }
}
