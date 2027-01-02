//! Standalone file references are exact searches, not provider tags or URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HashQuery {
    Md5(String),
    Sha256(String),
}

impl HashQuery {
    pub(crate) fn parse(input: &str) -> Option<Self> {
        let input = input.trim().to_ascii_lowercase();
        let (kind, value) = input.split_once([':', '=']).unwrap_or(("", &input));
        if !value.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        match (kind, value.len()) {
            ("" | "md5", 32) => Some(Self::Md5(value.into())),
            ("" | "sha256", 64) => Some(Self::Sha256(value.into())),
            _ => None,
        }
    }

    pub(crate) fn value(&self) -> &str {
        match self { Self::Md5(value) | Self::Sha256(value) => value }
    }

    pub(crate) fn column(&self) -> &'static str {
        match self { Self::Md5(_) => "md5", Self::Sha256(_) => "sha256" }
    }
}

/// A drive, UNC share, or absolute POSIX path. Don't treat an ordinary
/// search containing slashes (or a URL) as a local file.
pub(crate) fn path_query(input: &str) -> Option<(&str, bool)> {
    let value = input.trim();
    let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
    let bytes = value.as_bytes();
    let windows = value.starts_with("\\\\") || value.starts_with("//") ||
        (bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':')
         && (bytes.len() == 2 || matches!(bytes.get(2), Some(b'/' | b'\\'))));
    (windows || value.starts_with('/')).then_some((value, windows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_standalone_exact_hashes() {
        let md5 = "AB".repeat(16);
        let sha = "CD".repeat(32);
        for (s, expected) in [(md5.clone(), HashQuery::Md5(md5.to_lowercase())),
            (format!("MD5:{md5}"), HashQuery::Md5(md5.to_lowercase())),
            (format!("md5={md5}"), HashQuery::Md5(md5.to_lowercase())),
            (format!(" SHA256:{sha} "), HashQuery::Sha256(sha.to_lowercase())),
            (sha.clone(), HashQuery::Sha256(sha.to_lowercase()))] {
            assert_eq!(HashQuery::parse(&s), Some(expected));
        }
        for s in [format!("md5:{sha}"), format!("sha256:{md5}"), format!("{md5} cat"), "md5:xyz".into(), "a".repeat(40)] {
            assert!(HashQuery::parse(&s).is_none());
        }
    }

    #[test]
    fn recognizes_absolute_paths_only() {
        for p in [r#"W:"#, r#"W:\\Archive"#, r#""W:\\A file.mp4""#, "W:/Archive", r#"\\server\share\folder"#, "/mnt/library"] {
            assert!(path_query(p).is_some(), "{p}");
        }
        for p in ["ordinary text", "foo/bar", "https://example.invalid/a", "md5:abcd", "C:relative"] {
            assert!(path_query(p).is_none(), "{p}");
        }
    }
}
