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
}

impl Root {
    pub fn dir(&self) -> PathBuf {
        expand(&self.path)
    }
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
                },
                Root {
                    name: "nirudaw".into(),
                    path: "~/Music/NIRUDAW".into(),
                    kind: RootKind::Nirudaw,
                },
                Root {
                    name: "drum-machines".into(),
                    path: "~/Music/Drum-machines".into(),
                    kind: RootKind::Library,
                },
                Root {
                    name: "samples".into(),
                    path: "~/Music/Samples".into(),
                    kind: RootKind::Library,
                },
            ],
            quiet_seconds: 20,
            sync_rpp_bak: false,
            pull_new: true,
            host: String::new(),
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
        assert!(c.check().is_ok());
        let bad: Config = toml::from_str("enabled = true\nserver = \"y\"\n").unwrap();
        assert!(bad.check().is_err());
    }
}
