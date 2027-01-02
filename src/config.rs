//! `~/.config/niruvault/config.toml`: the server(s), the folders and the
//! sync rules.

use crate::util::{config_dir, home, write_atomic};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RootKind {
    /// Each subfolder holding a `.RPP` is a project.
    Reaper,
    /// Each subfolder holding `project.json` or `autosave.json` is a project.
    Nirudaw,
    /// Each subfolder is a project.
    Folders,
    /// The whole folder is one library that merges instead of conflicting.
    Library,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Root {
    pub name: String,
    pub path: String,
    pub kind: RootKind,
    /// Libraries only: folders (or files) inside, relative paths, that
    /// NIRUVAULT does not manage at all. Their files are not sent or
    /// fetched, are never deleted anywhere, and what the vault already
    /// holds of them stays there unchanged as history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

impl Root {
    pub fn dir(&self) -> PathBuf {
        expand(&self.path)
    }
}

/// Where `nirux samples` keeps its collections when samples.toml does not
/// say otherwise. Known here as well so the exclusion holds even before
/// that file exists or when it cannot be read.
pub const NIRUX_SAMPLES_DEFAULTS: &[(&str, &str)] = &[
    (
        "NIRU Drum Samples",
        "~/Music/Drum-machines/NIRU Drum Samples",
    ),
    ("NIRU Instruments", "~/Music/Instruments/NIRU Instruments"),
];

/// The folders `nirux samples` manages on this computer: the built-in
/// defaults, plus every collection of `~/.config/nirux/samples.toml`
/// (`[samples] collections` and `[samples.local]`). A collection without a
/// `[samples.local]` entry is in ~/Music/NAME, as nirux samples does it.
pub fn nirux_sample_dirs() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = NIRUX_SAMPLES_DEFAULTS
        .iter()
        .map(|(_, p)| expand(p))
        .collect();
    let file = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("nirux/samples.toml");
    if let Ok(text) = std::fs::read_to_string(file) {
        out.extend(sample_dirs_from(&text));
    }
    out.sort();
    out.dedup();
    out
}

fn sample_dirs_from(text: &str) -> Vec<PathBuf> {
    let Ok(v) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let Some(s) = v.get("samples").and_then(|s| s.as_table()) else {
        return Vec::new();
    };
    let local = s.get("local").and_then(|l| l.as_table());
    let mut out = Vec::new();
    if let Some(l) = local {
        for p in l.values().filter_map(|p| p.as_str()) {
            out.push(expand(p));
        }
    }
    if let Some(cs) = s.get("collections").and_then(|c| c.as_array()) {
        for c in cs.iter().filter_map(|c| c.as_str()) {
            if c.is_empty() || c.contains('/') || local.is_some_and(|l| l.contains_key(c)) {
                continue;
            }
            match NIRUX_SAMPLES_DEFAULTS.iter().find(|(n, _)| *n == c) {
                Some((_, p)) => out.push(expand(p)),
                None => out.push(home().join("Music").join(c)),
            }
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    /// The SSH destination (`niru@nifelheim`), or `local` to run the
    /// command here (tests, or a vault on this computer).
    pub ssh: String,
    /// What runs on the server.
    pub command: String,
}

fn yes() -> bool {
    true
}
fn quiet() -> u64 {
    20
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Off until `niruvault init` (or the owner) turns it on.
    #[serde(default)]
    pub enabled: bool,
    /// The server in use (a name from `servers`).
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub servers: Vec<Server>,
    #[serde(default)]
    pub roots: Vec<Root>,
    /// Seconds without writes before a changed project is pushed.
    #[serde(default = "quiet")]
    pub quiet_seconds: u64,
    /// Sync REAPER's `.RPP-bak` files too (the vault keeps versions anyway).
    #[serde(default)]
    pub sync_rpp_bak: bool,
    /// Fetch projects that exist only on the server.
    #[serde(default = "yes")]
    pub pull_new: bool,
    /// This computer's name in the vault (default: the host name).
    #[serde(default)]
    pub host: String,
    /// Leave the folders `nirux samples` manages out of every library they
    /// are in (see `nirux_sample_dirs`).
    #[serde(default = "yes")]
    pub nirux_samples: bool,
    /// Keep NIRUDAW's user library (presets, templates, phrases, saved
    /// kits, keys, desk settings) the same on every computer (see
    /// `userlib`). On unless turned off (`niruvault library off`).
    #[serde(default = "yes")]
    pub nirudaw_library: bool,
    /// Where first-time backups go (`SSH:DIR`, or `local:DIR` for a folder
    /// here). Empty: the server's `/srv/archive/daw-preimport`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backup: String,
}

pub const DEFAULT_COMMAND: &str = ".local/bin/niruvault serve --store /srv/vault";

impl Default for Config {
    fn default() -> Self {
        Config {
            enabled: false,
            server: "nifelheim".into(),
            servers: vec![Server {
                name: "nifelheim".into(),
                ssh: "niru@nifelheim".into(),
                command: DEFAULT_COMMAND.into(),
            }],
            roots: vec![
                Root {
                    name: "reaper".into(),
                    path: "~/Music/Reaper-projects".into(),
                    kind: RootKind::Reaper,
                    exclude: vec![],
                },
                Root {
                    name: "nirudaw".into(),
                    path: "~/Music/NIRUDAW".into(),
                    kind: RootKind::Nirudaw,
                    exclude: vec![],
                },
                Root {
                    name: "drum-machines".into(),
                    path: "~/Music/Drum-machines".into(),
                    kind: RootKind::Library,
                    exclude: vec![],
                },
                Root {
                    name: "samples".into(),
                    path: "~/Music/Samples".into(),
                    kind: RootKind::Library,
                    exclude: vec![],
                },
            ],
            quiet_seconds: 20,
            sync_rpp_bak: false,
            pull_new: true,
            host: String::new(),
            nirux_samples: true,
            nirudaw_library: true,
            backup: String::new(),
        }
    }
}

pub fn path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else if p == "~" {
        home()
    } else {
        PathBuf::from(p)
    }
}

impl Config {
    /// The config, or the defaults (switched off) when there is none.
    pub fn load() -> Result<Config, String> {
        Self::load_from(&path())
    }

    pub fn load_from(p: &Path) -> Result<Config, String> {
        match std::fs::read_to_string(p) {
            Ok(text) => {
                let c: Config =
                    toml::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
                c.check()?;
                Ok(c)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    }

    pub fn check(&self) -> Result<(), String> {
        let mut names = std::collections::HashSet::new();
        for r in &self.roots {
            if r.name.is_empty() || r.name.contains('/') || !names.insert(&r.name) {
                return Err(format!(
                    "root name {:?} must be unique, without '/'",
                    r.name
                ));
            }
            for x in &r.exclude {
                let x = x.trim_matches('/');
                if r.kind != RootKind::Library {
                    return Err(format!(
                        "root {:?}: exclude works on libraries only",
                        r.name
                    ));
                }
                if x.is_empty() || !crate::manifest::safe_rel(x) {
                    return Err(format!(
                        "root {:?}: exclude {x:?} must be a path inside the library",
                        r.name
                    ));
                }
            }
        }
        if self.enabled && self.server().is_none() {
            return Err(format!("server {:?} is not in [[servers]]", self.server));
        }
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        let p = path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let text = format!(
            "# NIRUVAULT: sync of DAW projects and libraries through a server.\n# See `niruvault --help` and the NIRUX manual (Extras, NIRUVAULT).\n\n{}",
            toml::to_string_pretty(self).map_err(|e| e.to_string())?
        );
        write_atomic(&p, text.as_bytes()).map_err(|e| e.to_string())
    }

    pub fn server(&self) -> Option<&Server> {
        self.servers
            .iter()
            .find(|s| s.name == self.server)
            .or_else(|| {
                if self.server.is_empty() {
                    self.servers.first()
                } else {
                    None
                }
            })
    }

    pub fn host(&self) -> String {
        if self.host.is_empty() {
            crate::util::hostname()
        } else {
            self.host.clone()
        }
    }

    pub fn root(&self, name: &str) -> Option<&Root> {
        self.roots.iter().find(|r| r.name == name)
    }

    /// The roots the engine works on: the configured ones, plus the
    /// NIRUDAW library's mirror when that is on (never written to the
    /// config file).
    pub fn with_userlib(mut self) -> Config {
        if self.nirudaw_library && self.root(crate::userlib::ID).is_none() {
            self.roots.push(Root {
                name: crate::userlib::ID.into(),
                path: crate::userlib::mirror_dir().to_string_lossy().to_string(),
                kind: RootKind::Library,
                exclude: vec![],
            });
        }
        if let Some(r) = self.references_root() {
            self.roots.push(r);
        }
        self
    }

    /// NIRUDAW's reference songs as a library of their own (with the
    /// NIRUDAW library, and not when the config names that root itself).
    pub fn references_root(&self) -> Option<Root> {
        (self.nirudaw_library && self.root(crate::userlib::REFS_ID).is_none()).then(|| Root {
            name: crate::userlib::REFS_ID.into(),
            path: crate::userlib::Dirs::here()
                .references()
                .to_string_lossy()
                .to_string(),
            kind: RootKind::Library,
            exclude: vec![],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_and_are_off() {
        let c = Config::default();
        assert!(!c.enabled);
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back, c);
        assert_eq!(c.server().unwrap().ssh, "niru@nifelheim");
        assert_eq!(c.root("reaper").unwrap().kind, RootKind::Reaper);
    }

    #[test]
    fn a_short_config_takes_the_defaults_for_the_rest() {
        let c: Config = toml::from_str("enabled = true\nserver = \"x\"\n[[servers]]\nname=\"x\"\nssh=\"local\"\ncommand=\"true\"\n").unwrap();
        assert_eq!(c.quiet_seconds, 20);
        assert!(c.pull_new);
        assert!(c.nirudaw_library, "the NIRUDAW library is on by default");
        assert!(c.check().is_ok());
        // The reference songs come with it, as a library of their own.
        let w = c.clone().with_userlib();
        let r = w.root(crate::userlib::REFS_ID).expect("references");
        assert_eq!(r.kind, RootKind::Library);
        assert!(r.path.ends_with("nirudaw/references"), "{}", r.path);
        let off = Config {
            nirudaw_library: false,
            ..c.clone()
        };
        assert!(off.with_userlib().root(crate::userlib::REFS_ID).is_none());
        let bad: Config = toml::from_str("enabled = true\nserver = \"y\"\n").unwrap();
        assert!(bad.check().is_err());
    }

    #[test]
    fn nirux_sample_folders_come_from_samples_toml() {
        let home = crate::util::home();
        let d = sample_dirs_from(
            "[samples]\ncollections = [\"NIRU Drum Samples\", \"Field\", \"Pads\", \"a/b\"]\n\n[samples.local]\n\"Field\" = \"~/Audio/Field\"\n",
        );
        assert!(d.contains(&home.join("Music/Drum-machines/NIRU Drum Samples")));
        assert!(d.contains(&home.join("Audio/Field")));
        assert!(d.contains(&home.join("Music/Pads")));
        assert_eq!(d.len(), 3);
        assert!(sample_dirs_from("not toml [").is_empty());
        assert!(sample_dirs_from("[other]\nx = 1\n").is_empty());
    }

    #[test]
    fn exclude_is_for_libraries_and_stays_inside() {
        let mut c = Config::default();
        c.roots[2].exclude = vec!["NIRU Drum Samples/".into()];
        assert!(c.check().is_ok());
        c.roots[2].exclude = vec!["../x".into()];
        assert!(c.check().is_err());
        c.roots[2].exclude = vec![];
        c.roots[0].exclude = vec!["x".into()];
        assert!(c.check().is_err());
        let t = toml::to_string(&Config::default()).unwrap();
        assert!(
            !t.contains("exclude"),
            "no empty exclude lists in saved configs"
        );
    }
}
