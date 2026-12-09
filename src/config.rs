use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::harness::HarnessKind;

/// Environment variable overriding the data directory (defaults to `data` for
/// Claude and `data-agy` for Agy so both harnesses can run side-by-side).
pub const DATA_DIR_ENV: &str = "CLAT_DATA_DIR";

/// Environment variable overriding the shared memory directory (defaults to
/// `<root>/data/memory` so memories are shared across side-by-side instances).
pub const MEMORY_DIR_ENV: &str = "CLAT_MEMORY_DIR";

pub struct Paths {
    pub root: PathBuf,
    pub skills_dir: PathBuf,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub db_backup_path: PathBuf,
    pub memory_dir: PathBuf,
    pub memory_db_path: PathBuf,
}

impl Paths {
    pub fn resolve_for(harness: HarnessKind) -> anyhow::Result<Self> {
        let root = find_project_root()?;
        let skills_dir = root.join("skills");
        let data_dir = resolve_data_dir(&root, harness);
        let db_path = data_dir.join("cc.db");
        let db_backup_path = data_dir.join("cc.db.bak");

        // Share agent-memory across side-by-side harness instances by default
        // so knowledge stored by Claude agents is searchable by agy agents and vice versa.
        let (memory_dir, memory_db_path) = match std::env::var(MEMORY_DIR_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            Some(dir) => {
                let p = resolve_relative(&root, Path::new(&dir));
                let db = p.join("memory.db");
                (p, db)
            }
            None => {
                let shared_data = root.join("data");
                (shared_data.join("memory"), shared_data.join("memory.db"))
            }
        };

        Ok(Self {
            root,
            skills_dir,
            data_dir,
            db_path,
            db_backup_path,
            memory_dir,
            memory_db_path,
        })
    }

    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.data_dir).context("failed to create data directory")?;
        std::fs::create_dir_all(&self.memory_dir).context("failed to create memory directory")?;
        Ok(())
    }

    pub fn exo_session_file_for(&self, harness: HarnessKind) -> PathBuf {
        match harness {
            HarnessKind::Claude => self.data_dir.join("exo-session-id"),
            HarnessKind::Agy => self.data_dir.join("exo-session-id-agy"),
        }
    }

    pub fn project_session_file_for(&self, project_id: &str, harness: HarnessKind) -> PathBuf {
        match harness {
            HarnessKind::Claude => self.data_dir.join(format!("pm-session-{project_id}")),
            HarnessKind::Agy => self.data_dir.join(format!("pm-session-{project_id}-agy")),
        }
    }
}

/// Resolve the per-harness data directory (`CLAT_DATA_DIR`, or `data` for
/// Claude and `data-agy` for Agy).
pub fn resolve_data_dir(root: &Path, harness: HarnessKind) -> PathBuf {
    if let Some(dir) = std::env::var(DATA_DIR_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        return resolve_relative(root, Path::new(&dir));
    }
    match harness {
        HarnessKind::Claude => root.join("data"),
        HarnessKind::Agy => root.join("data-agy"),
    }
}

fn resolve_relative(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn find_project_root() -> anyhow::Result<PathBuf> {
    let mut dir = std::env::current_dir().context("failed to get current directory")?;
    loop {
        if dir.join("Cargo.toml").exists() && dir.join("skills").exists() {
            return Ok(dir);
        }
        if !dir.pop() {
            break;
        }
    }
    // Fall back to current directory
    std::env::current_dir().context("failed to get current directory")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::HarnessKind;

    #[test]
    fn resolve_data_dir_isolates_claude_and_agy() {
        let root = Path::new("/repo");
        assert_eq!(
            resolve_data_dir(root, HarnessKind::Claude),
            PathBuf::from("/repo/data")
        );
        assert_eq!(
            resolve_data_dir(root, HarnessKind::Agy),
            PathBuf::from("/repo/data-agy")
        );
    }

    #[test]
    fn per_harness_sockets_and_mcp_ports_do_not_collide() {
        assert_ne!(
            crate::permission::session_socket_path_for(HarnessKind::Claude),
            crate::permission::session_socket_path_for(HarnessKind::Agy),
        );
        assert_ne!(
            crate::mcp::mcp_port_for(HarnessKind::Claude),
            crate::mcp::mcp_port_for(HarnessKind::Agy),
        );
    }
}
