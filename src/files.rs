use anyhow::{Context, Result};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

/// Go kept configuration and public files in the working directory and
/// private state next to its executable. A data directory can unify both.
#[derive(Clone)]
pub struct Paths {
    pub state: PathBuf,
    pub config: PathBuf,
    pub releases: PathBuf,
}

impl Paths {
    pub fn new(work: &Path, state: &Path) -> Self {
        Self {
            state: state.to_owned(),
            config: work.join("config.yml"),
            releases: work.join("public/releases"),
        }
    }

    pub fn db(&self) -> PathBuf {
        self.state.join("db/numruster.sqlite3")
    }
}

/// Write in the destination directory so a failed export leaves the prior file intact.
pub fn atomic_write(
    path: &Path,
    public: bool,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    write(tmp.as_file_mut())?;
    tmp.flush()?;
    #[cfg(unix)]
    if public {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("cannot publish {}", path.display()))?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn optional_file(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        value => value.with_context(|| format!("cannot read {}", path.display())),
    }
}
