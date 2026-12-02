use std::{
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

use crate::directory::Directory;

#[cfg(target_os = "macos")]
use {
    crate::directory,
    std::{ffi::CString, os::unix::fs::MetadataExt},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    #[cfg(target_os = "macos")]
    Apfs,
    #[cfg(target_os = "linux")]
    LinuxReflink,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            #[cfg(target_os = "macos")]
            Self::Apfs => "apfs",
            #[cfg(target_os = "linux")]
            Self::LinuxReflink => "linux-reflink",
        }
    }
}

pub fn probe(directory: &Path) -> Result<Backend, String> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    let parent = Directory::open_absolute(directory).map_err(|error| error.to_string())?;
    let name = format!(".ramiz-probe-{}-{nonce}", std::process::id());
    let name = OsStr::new(&name);
    parent
        .mkdir_with_mode(name, 0o700)
        .map_err(|error| format!("create probe in {}: {error}", directory.display()))?;
    let probe = parent
        .descendant(Path::new(name), false)
        .map_err(|error| error.to_string())?;
    let result = (|| {
        let mut file = probe.open_at(
            OsStr::new("source"),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
        )?;
        file.write_all(b"ramiz-cow-probe")?;
        clone_open(&file, &probe, OsStr::new("target")).map(|cloned| cloned.backend)
    })();
    parent
        .remove_owned_directory(name, &probe, false)
        .map_err(|error| format!("remove probe in {}: {error}", directory.display()))?;
    result.map_err(|error| error.to_string())
}

pub fn open_source(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("clone source is no longer a regular file"));
    }
    Ok(file)
}

pub struct ClonedFile {
    backend: Backend,
    pub file: File,
    pub metadata: Option<Metadata>,
}

pub fn clone_at(source: &Path, target: &Directory, name: &OsStr) -> io::Result<ClonedFile> {
    clone_open(&open_source(source)?, target, name)
}

fn clone_open(source: &File, target: &Directory, name: &OsStr) -> io::Result<ClonedFile> {
    #[cfg(target_os = "macos")]
    {
        let leaf = directory::leaf(name)?;
        const CLONE_NOOWNERCOPY: u32 = 0x0002;
        // SAFETY: both descriptors and the destination leaf live through the call.
        directory::syscall(unsafe {
            libc::fclonefileat(
                source.as_raw_fd(),
                target.fd(),
                leaf.as_ptr(),
                CLONE_NOOWNERCOPY,
            )
        })?;
        let file = target.open_at(name, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(io::Error::other(
                "cloned file was replaced before normalization",
            ));
        }
        Ok(ClonedFile {
            backend: Backend::Apfs,
            file,
            metadata: Some(metadata),
        })
    }
    #[cfg(target_os = "linux")]
    {
        const FICLONE: libc::Ioctl = 0x4004_9409;
        let file = target.open_at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
        // SAFETY: both file descriptors live through the call.
        let result = unsafe { libc::ioctl(file.as_raw_fd(), FICLONE, source.as_raw_fd()) };
        if result != 0 {
            let error = io::Error::last_os_error();
            target.unlink(name)?;
            return Err(error);
        }
        Ok(ClonedFile {
            backend: Backend::LinuxReflink,
            file,
            metadata: None,
        })
    }
}

#[cfg(unix)]
pub fn capture_umask() -> u32 {
    // SAFETY: Ramiz calls this once before starting materialization workers.
    let mask = unsafe { libc::umask(0) };
    unsafe { libc::umask(mask) };
    mask as u32
}

#[cfg(not(unix))]
pub fn capture_umask() -> u32 {
    0
}

pub fn normalize_clean_file(file: &File, executable: bool, umask: u32) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    remove_xattrs(file)?;

    let requested = if executable { 0o777 } else { 0o666 };
    file.set_permissions(fs::Permissions::from_mode(requested & !umask))?;
    let now = SystemTime::now();
    file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))
}

#[cfg(target_os = "macos")]
fn remove_xattrs(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: the fd is live and a null buffer requests the required size.
    let size = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    if size == 0 {
        return Ok(());
    }
    let mut names = vec![0u8; size as usize];
    // SAFETY: the buffer has the advertised capacity and the fd is live.
    let read = unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len(), 0) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    names.truncate(read as usize);
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = CString::new(name)?;
        // SAFETY: both the fd and attribute name are valid for this call.
        directory::syscall(unsafe { libc::fremovexattr(fd, name.as_ptr(), 0) })?;
    }
    Ok(())
}

pub fn existing_directory(path: &Path) -> Result<PathBuf, String> {
    let mut candidate = path;
    loop {
        match fs::canonicalize(candidate) {
            Ok(path) if path.is_dir() => return Ok(path),
            Ok(_) => return Err(format!("{} is not a directory", candidate.display())),
            Err(_) => {
                candidate = candidate
                    .parent()
                    .ok_or_else(|| format!("no existing parent for {}", path.display()))?;
            }
        }
    }
}
