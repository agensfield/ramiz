use std::{
    ffi::{OsStr, OsString},
    fs::{self, Metadata},
    io::{self, Read, Write},
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

use crate::directory::Directory;

/// A successful Git registration must prove both sides of the link before
/// Ramiz can write to it or remove it.
pub struct Worktree {
    root: PathBuf,
    directory: Directory,
    admin: PathBuf,
    admin_directory: Directory,
}

impl Worktree {
    pub fn capture(root: &Path, common: &Path) -> io::Result<Self> {
        let directory = Directory::open(root)?;
        let admin = admin_path(&directory, root)?;
        if admin.parent() != Some(fs::canonicalize(common)?.join("worktrees").as_path()) {
            return Err(io::Error::other(
                "destination Git file does not name a linked worktree",
            ));
        }
        let admin_directory = Directory::open(&admin)?;
        let worktree = Self {
            root: root.to_path_buf(),
            directory,
            admin,
            admin_directory,
        };
        worktree.verify()?;
        Ok(worktree)
    }

    pub fn verify(&self) -> io::Result<()> {
        self.verify_identity()?;
        if admin_path(&self.directory, &self.root)? != self.admin {
            return Err(io::Error::other("worktree Git file changed"));
        }
        Ok(())
    }

    fn verify_identity(&self) -> io::Result<()> {
        if fs::canonicalize(&self.root)? != self.root
            || !is_same_directory(&self.directory, &self.root)?
            || !is_same_directory(&self.admin_directory, &self.admin)?
            || back_reference(&self.admin_directory, &self.admin)? != self.root.join(".git")
        {
            return Err(io::Error::other(
                "worktree path or Git registration changed",
            ));
        }
        Ok(())
    }

    pub fn remove(&self, keep_empty: bool) -> io::Result<()> {
        self.verify_identity()?;
        match admin_path(&self.directory, &self.root) {
            Ok(admin) if admin == self.admin => {}
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && matches!(fs::symlink_metadata(self.root.join(".git")), Err(error) if error.kind() == io::ErrorKind::NotFound) =>
                {}
            _ => return Err(io::Error::other("worktree Git file changed")),
        }
        match fs::symlink_metadata(self.admin.join("locked")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(io::Error::other("worktree was locked during add")),
        }
        // Git's path-based recursive removal can follow a replaced directory.
        // Pre-hook rollback has the two exact directories from registration
        // and removes each through its verified parent and owned descriptor.
        remove_owned(&self.root, &self.directory, keep_empty)?;
        remove_owned(&self.admin, &self.admin_directory, false)
    }

    pub fn install_index(&self, bytes: &[u8]) -> io::Result<()> {
        self.verify()?;
        let temporary = OsStr::new("index.lock");
        let mut file = self
            .admin_directory
            .open_at(temporary, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            self.admin_directory.rename(temporary, OsStr::new("index"))
        })();
        if result.is_err() {
            let _ = self.admin_directory.unlink(temporary);
        }
        result?;
        self.admin_directory.file().sync_all()
    }

    pub fn directory(&self) -> &Directory {
        &self.directory
    }

    pub fn admin(&self) -> &Path {
        &self.admin
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

fn is_same_directory(directory: &Directory, path: &Path) -> io::Result<bool> {
    let held = directory.file().metadata()?;
    let current = fs::symlink_metadata(path)?;
    Ok(current.is_dir() && identity(&held) == identity(&current))
}

fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn admin_path(directory: &Directory, root: &Path) -> io::Result<PathBuf> {
    let raw = read_link(directory, ".git")?;
    let raw = raw
        .strip_prefix(b"gitdir: ")
        .ok_or_else(|| io::Error::other("destination does not have a Git file"))?;
    resolve_link(root, raw)
}

fn read_link(directory: &Directory, name: &str) -> io::Result<Vec<u8>> {
    let file = directory.open_at(
        OsStr::new(name),
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(
            "worktree registration link is not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(16 * 1024).read_to_end(&mut bytes)?;
    let end = bytes
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
        .map_or(0, |index| index + 1);
    bytes.truncate(end);
    if bytes.is_empty() {
        return Err(io::Error::other("empty worktree registration link"));
    }
    Ok(bytes)
}

fn resolve_link(base: &Path, raw: &[u8]) -> io::Result<PathBuf> {
    fs::canonicalize(base.join(OsString::from_vec(raw.to_vec())))
}

fn back_reference(directory: &Directory, admin: &Path) -> io::Result<PathBuf> {
    let raw = read_link(directory, "gitdir")?;
    let path = admin.join(OsString::from_vec(raw));
    if path.file_name() != Some(OsStr::new(".git")) {
        return Err(io::Error::other(
            "worktree registration does not name a Git file",
        ));
    }
    Ok(fs::canonicalize(path.parent().expect("Git file has a parent"))?.join(".git"))
}

fn remove_owned(path: &Path, owned: &Directory, keep_empty: bool) -> io::Result<()> {
    let parent = path.parent().expect("linked directory has a parent");
    if fs::canonicalize(parent)? != parent {
        return Err(io::Error::other("worktree parent moved before cleanup"));
    }
    // Walk from the filesystem root without following any symlink.
    let directory = Directory::open_absolute(parent)?;
    directory.remove_owned_directory(
        path.file_name().expect("linked directory has a name"),
        owned,
        keep_empty,
    )
}
