//! Index exclusion rules - a straight port of SearchIndexService.IsExcludedFromIndex. The lists
//! themselves stay owned by C# (it passes them in via fe_set_exclusions) so there is one source of
//! truth; this only compiles them into a shape that is cheap to test per entry.

use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct ExclusionConfig {
    /// App-owned folders, matched as "TrailingSlash(path) starts with prefix" (prefix ends in '\').
    pub app_prefixes: Vec<String>,
    /// Plain substring matches, e.g. "\AppData\Local\Temp\".
    pub contains: Vec<String>,
    /// Whole path segments, e.g. "node_modules".
    pub segments: Vec<String>,
    /// User-configured excluded folders (Control Centre) - the folder itself and everything below.
    pub user_excluded: Vec<String>,
}

#[derive(Default, Debug)]
pub struct Exclusions {
    app_prefixes: Vec<String>,
    contains: Vec<String>,
    segments: HashSet<String>,
    user_excluded: Vec<String>,
}

/// Case folding stand-in for .NET's OrdinalIgnoreCase. Identical for ASCII, which is what every
/// built-in rule is; close enough for user paths.
pub fn fold(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        s.to_lowercase()
    }
}

impl Exclusions {
    pub fn new(cfg: &ExclusionConfig) -> Self {
        Exclusions {
            app_prefixes: cfg
                .app_prefixes
                .iter()
                .map(|p| {
                    let mut f = fold(p.trim_end_matches(['\\', '/']));
                    f.push('\\');
                    f
                })
                .collect(),
            contains: cfg.contains.iter().map(|c| fold(c)).collect(),
            segments: cfg.segments.iter().map(|s| fold(s)).collect(),
            user_excluded: cfg
                .user_excluded
                .iter()
                .map(|p| fold(p.trim_end_matches(['\\', '/'])))
                .filter(|p| !p.is_empty())
                .collect(),
        }
    }

    pub fn is_excluded(&self, path: &str) -> bool {
        self.is_excluded_folded(&fold(path))
    }

    /// `lower` must already be folded with [`fold`].
    pub fn is_excluded_folded(&self, lower: &str) -> bool {
        let trimmed = lower.trim_end_matches(['\\', '/']);
        for p in &self.app_prefixes {
            // (trimmed + "\").StartsWith(p)
            let n = trimmed.len() + 1;
            if n == p.len() {
                if &p[..p.len() - 1] == trimmed {
                    return true;
                }
            } else if n > p.len() && trimmed.starts_with(p.as_str()) {
                return true;
            }
        }

        if self.contains.iter().any(|c| lower.contains(c.as_str())) {
            return true;
        }

        if !self.segments.is_empty()
            && lower
                .split(['\\', '/'])
                .any(|s| !s.is_empty() && self.segments.contains(s))
        {
            return true;
        }

        self.user_excluded.iter().any(|ex| {
            lower == ex || (lower.len() > ex.len() && lower.starts_with(ex.as_str()) && lower.as_bytes()[ex.len()] == b'\\')
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex() -> Exclusions {
        Exclusions::new(&ExclusionConfig {
            app_prefixes: vec![r"C:\Users\a\AppData\Local\FileExplorerApp\".into()],
            contains: vec![r"\AppData\Local\Temp\".into()],
            segments: vec!["node_modules".into(), "$RECYCLE.BIN".into()],
            user_excluded: vec![r"D:\Skip".into()],
        })
    }

    #[test]
    fn matches_like_csharp() {
        let e = ex();
        assert!(e.is_excluded(r"C:\Users\a\AppData\Local\FileExplorerApp"));
        assert!(e.is_excluded(r"C:\Users\a\AppData\Local\FileExplorerApp\x.db"));
        assert!(!e.is_excluded(r"C:\Users\a\AppData\Local\FileExplorerAppOther"));
        assert!(e.is_excluded(r"C:\Users\a\AppData\Local\Temp\f.txt"));
        // The Temp folder itself has no trailing slash, so only the segment rule could catch it.
        assert!(!e.is_excluded(r"C:\Users\a\AppData\Local\Temp"));
        assert!(e.is_excluded(r"D:\proj\NODE_MODULES\x"));
        assert!(e.is_excluded(r"D:\skip"));
        assert!(e.is_excluded(r"D:\Skip\a"));
        assert!(!e.is_excluded(r"D:\Skipper"));
    }
}
