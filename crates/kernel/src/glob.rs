//! Pure zero-dependency relative-path glob matcher shared across workspace layers.
//!
//! Supports `*` (single-segment wildcard), `?` (single-character wildcard), `**` (zero or more
//! path segments), and plain directory prefixes (`crates/front/tui` matches
//! `crates/front/tui/src/lib.rs`). Path matching is ASCII case-insensitive on Windows and
//! case-sensitive on Unix.

/// Compare two single path segments using platform case sensitivity (ASCII case-insensitive on
/// Windows, exact on Unix).
#[must_use]
pub fn eq_path_segment(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Match a slash-normalized relative path against a glob pattern (`*`, `**`, `?`) or directory
/// prefix (`crates/front/tui` matches `crates/front/tui/src/lib.rs`).
#[must_use]
pub fn path_matches_pattern(rel_path: &str, pattern: &str) -> bool {
    let path_norm = rel_path.replace('\\', "/");
    let path_trimmed = path_norm.trim_start_matches("./").trim_matches('/');
    let glob_norm = pattern.replace('\\', "/");
    let glob_trimmed = glob_norm.trim().trim_start_matches("./").trim_matches('/');
    if glob_trimmed.is_empty() {
        return false;
    }
    let path_segs: Vec<&str> = path_trimmed.split('/').filter(|s| !s.is_empty()).collect();
    let glob_segs: Vec<&str> = glob_trimmed.split('/').filter(|s| !s.is_empty()).collect();

    if match_segments(&path_segs, &glob_segs) {
        return true;
    }
    if !glob_trimmed.contains(['*', '?']) && path_segs.len() > glob_segs.len() {
        return glob_segs
            .iter()
            .zip(path_segs.iter())
            .all(|(p, s)| eq_path_segment(p, s));
    }
    false
}

fn match_segments(path: &[&str], pat: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            let rest_pat = pat.get(1..).unwrap_or_default();
            if match_segments(path, rest_pat) {
                return true;
            }
            path.get(1..).is_some_and(|rest| match_segments(rest, pat))
        }
        (Some(p), Some(s)) => {
            wildcard_match(s, p)
                && match_segments(
                    path.get(1..).unwrap_or_default(),
                    pat.get(1..).unwrap_or_default(),
                )
        }
        _ => false,
    }
}

fn wildcard_match(text: &str, pat: &str) -> bool {
    let norm = |s: &str| -> Vec<char> {
        if cfg!(windows) {
            s.to_ascii_lowercase().chars().collect()
        } else {
            s.chars().collect()
        }
    };
    let (t, p) = (norm(text), norm(pat));
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        let tc = t.get(ti).copied();
        let pc = p.get(pi).copied();
        if pc == Some('*') {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if pc == Some('?') || (pc.is_some() && pc == tc) {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while p.get(pi) == Some(&'*') {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exact_wildcards_globstar_and_dir_prefix() {
        assert!(path_matches_pattern("src/lib.rs", "src/*.rs"));
        assert!(path_matches_pattern("a/b/c/mod.rs", "a/**/mod.rs"));
        assert!(path_matches_pattern("a/mod.rs", "a/**/mod.rs"));
        assert!(path_matches_pattern(
            "crates/front/tui/src/lib.rs",
            "crates/front/tui"
        ));
        assert!(path_matches_pattern(
            r"crates\front\tui\src\lib.rs",
            "./crates/front/tui/"
        ));
        assert!(path_matches_pattern("foo1.rs", "foo?.rs"));
        assert!(!path_matches_pattern("foo12.rs", "foo?.rs"));
        assert!(!path_matches_pattern("src/lib.rs", ""));
        assert!(!path_matches_pattern("src/lib.rs", "tests/**"));
    }
}
