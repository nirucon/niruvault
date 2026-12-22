//! The agent's log: `~/.local/state/niruvault/agent.log`, cut to its last
//! half when it passes 1 MB.

use std::io::Write;

pub fn line(msg: &str) {
    let dir = crate::util::state_dir();
    let path = dir.join("agent.log");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(md) = std::fs::metadata(&path) {
        if md.len() > 1 << 20 {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let cut = text.len() / 2;
                let start = text[cut..].find('\n').map(|i| cut + i + 1).unwrap_or(cut);
                let _ = std::fs::write(&path, &text[start..]);
            }
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{} {msg}", crate::util::local_time(crate::util::now()));
    }
    if std::env::var_os("NIRUVAULT_TRACE").is_some() {
        eprintln!("niruvault: {msg}");
    }
}
