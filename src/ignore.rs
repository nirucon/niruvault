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
    // NIRUDAW's record journal (1.20): the takes of one computer, with its
    // paths; every computer keeps its own (it is never a project's).
    "recjournal.json",
];

#[derive(Clone, Debug, Default)]
pub struct Rules {
    pats: Vec<Pat>,
    /// Folders (or files) of the project NIRUVAULT does not manage at all,
    /// relative paths: the scan never enters them, and they are neither
    /// synced nor carried, nor counted as deleted (see `Engine::kept`).
    pruned: Vec<String>,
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

    /// A path inside the project that is not managed (`exclude_paths`).
    pub fn add_pruned(&mut self, rel: &str) {
        let rel = rel.trim_matches('/');
        if !rel.is_empty() && !self.pruned.iter().any(|p| p == rel) {
            self.pruned.push(rel.to_string());
        }
    }

    /// Whether `rel` is a not managed path or inside one (exact names).
    pub fn pruned(&self, rel: &str) -> bool {
        self.pruned.iter().any(|p| under(rel, p))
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

/// `rel` is `prefix` or a path inside it.
pub fn under(rel: &str, prefix: &str) -> bool {
    rel == prefix
        || (rel.len() > prefix.len()
            && rel.starts_with(prefix)
            && rel.as_bytes()[prefix.len()] == b'/')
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
        // NIRUDAW's record journal stays on each computer.
        assert!(r.ignored("recjournal.json", false));
        assert!(r.ignored("Song/recjournal.json", false));
        assert!(!r.ignored("Song/project.json", false));
    }

    #[test]
    fn pruned_paths_are_exact_prefixes() {
        let mut r = Rules::new(false);
        r.add_pruned("NIRU Drum Samples/");
        assert!(r.pruned("NIRU Drum Samples"));
        assert!(r.pruned("NIRU Drum Samples/P/kick.wav"));
        assert!(!r.pruned("NIRU Drum Samples 2/kick.wav"));
        assert!(!r.pruned("other/NIRU Drum Samples/kick.wav"));
        assert!(!r.pruned("niru drum samples"));
        assert!(!r.ignored("NIRU Drum Samples", true));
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
