//! What is never synced: caches, backups, partial and editor files, plus
//! the patterns of `.niruvaultignore` files.

use std::path::Path;

/// Always left out.
pub const DEFAULTS: &[&str] = &[
    "*.reapeaks",
    "*.reapindex",
    "*.peaks",
    "_Peaks/",
    "*~",
    ".#*",
    "*.tmp",
    "*.part",
    "*.swp",
    ".niruvault/",
    ".niruvault-*",
    ".DS_Store",
    "Thumbs.db",
    ".Trash-*/",
    "lost+found/",
];

#[derive(Clone, Debug, Default)]
pub struct Rules {
    pats: Vec<Pat>,
}

#[derive(Clone, Debug)]
struct Pat {
    glob: String,
    dir_only: bool,
    /// Matched against the whole relative path (the pattern has a '/').
    anchored: bool,
}

impl Rules {
    pub fn new(sync_rpp_bak: bool) -> Self {
        let mut r = Rules::default();
        for p in DEFAULTS {
            r.add(p);
        }
        if !sync_rpp_bak {
            r.add("*.rpp-bak");
        }
        r
    }

    pub fn add(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return;
        }
        let dir_only = line.ends_with('/');
        let body = line.trim_end_matches('/');
        let anchored = body.contains('/');
        self.pats.push(Pat {
            glob: body.trim_start_matches('/').to_ascii_lowercase(),
            dir_only,
            anchored,
        });
    }

    /// Add the lines of a `.niruvaultignore` in `dir`, if there is one.
    pub fn add_file(&mut self, dir: &Path) {
        if let Ok(text) = std::fs::read_to_string(dir.join(".niruvaultignore")) {
            for l in text.lines() {
                self.add(l);
            }
        }
    }

    /// Whether `rel` (relative, '/' separated) is left out.
    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        let lower = rel.to_ascii_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        self.pats.iter().any(|p| {
            (!p.dir_only || is_dir)
                && if p.anchored {
                    glob(&p.glob, &lower)
                } else {
                    glob(&p.glob, name)
                }
        })
    }
}

/// `*` (any run, not across '/') and `?` (one character).
pub fn glob(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = s.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' && t[ti] != '/' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            if t[mark] == '/' {
                return false;
            }
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_leave_out_caches_and_backups() {
        let r = Rules::new(false);
        assert!(r.ignored("Audio/kick.wav.reapeaks", false));
        assert!(r.ignored("media/VOC.wav.peaks", false));
        assert!(r.ignored("_Peaks", true));
        assert!(r.ignored("TEST.RPP-bak", false));
        assert!(r.ignored("old/x.rpp-bak", false));
        assert!(r.ignored(".niruvault", true));
        assert!(!r.ignored("TEST.RPP", false));
        assert!(!r.ignored("Media/ÅÄÖ take 1.wav", false));
        assert!(!r.ignored("_Peaks", false));
        assert!(!Rules::new(true).ignored("TEST.RPP-bak", false));
    }

    #[test]
    fn globs_and_anchored_patterns() {
        assert!(glob("*.wav", "a b.wav"));
        assert!(!glob("*.wav", "dir/a.wav"));
        assert!(glob("a?c", "abc"));
        assert!(glob("*", ""));
        let mut r = Rules::default();
        r.add("# comment");
        r.add("renders/");
        r.add("stems/*.wav");
        assert!(r.ignored("renders", true));
        assert!(!r.ignored("renders", false));
        assert!(r.ignored("stems/x.wav", false));
        assert!(!r.ignored("other/stems/x.wav", false));
    }
}
