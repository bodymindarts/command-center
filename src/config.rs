use std::path::PathBuf;

use anyhow::Context;

use crate::harness::HarnessKind;

pub struct Paths {
    pub root: PathBuf,
    pub skills_dir: PathBuf,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub db_backup_path: PathBuf,
}

impl Paths {
    pub fn resolve() -> anyhow::Result<Self> {
        let root = find_project_root()?;
        let skills_dir = root.join("skills");
        let data_dir = root.join("data");
        let db_path = data_dir.join("cc.db");
        let db_backup_path = data_dir.join("cc.db.bak");

        Ok(Self {
            root,
            skills_dir,
            data_dir,
            db_path,
            db_backup_path,
        })
    }

    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.data_dir).context("failed to create data directory")?;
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
