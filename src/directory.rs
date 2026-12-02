use std::{
    ffi::{CStr, CString, OsStr},
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path},
};

/// Write through a directory descriptor. A replaced or symlinked ancestor must
/// never redirect clone, metadata, or cleanup operations into another tree.
pub struct Directory(File);

impl Directory {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self(
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(path)?,
        ))
    }

    pub fn open_absolute(path: &Path) -> io::Result<Self> {
        let relative = path.strip_prefix("/").map_err(io::Error::other)?;
        Self::open(Path::new("/"))?.descendant(relative, false)
    }

    pub fn descendant(&self, path: &Path, create: bool) -> io::Result<Self> {
        let mut directory = Self(self.0.try_clone()?);
        for part in path.components() {
            let Component::Normal(name) = part else {
                return Err(io::Error::other("unsafe destination path"));
            };
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
            directory = match directory.open_at(name, flags) {
                Ok(next) => Self(next),
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    match directory.mkdir(name) {
                        Ok(()) => (),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(error) => return Err(error),
                    }
                    Self(directory.open_at(name, flags)?)
                }
                Err(error) => return Err(error),
            };
        }
        Ok(directory)
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub fn open_at(&self, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
        let name = leaf(name)?;
        // SAFETY: the directory descriptor and C string are live for the call.
        let fd = unsafe { libc::openat(self.fd(), name.as_ptr(), flags | libc::O_CLOEXEC, 0o666) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        self.mkdir_with_mode(name, 0o777)
    }

    pub fn mkdir_with_mode(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
        let name = leaf(name)?;
        // SAFETY: the descriptor and C string are live for the call.
        syscall(unsafe { libc::mkdirat(self.fd(), name.as_ptr(), mode) })
    }

    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        let name = leaf(name)?;
        // SAFETY: unlinkat removes just the named entry and does not follow it.
        syscall(unsafe { libc::unlinkat(self.fd(), name.as_ptr(), 0) })
    }

    pub fn symlink(&self, name: &OsStr, target: &[u8]) -> io::Result<()> {
        let name = leaf(name)?;
        let target = CString::new(target)?;
        // SAFETY: both strings and the directory descriptor are live for the call.
        syscall(unsafe { libc::symlinkat(target.as_ptr(), self.fd(), name.as_ptr()) })
    }

    pub fn hardlink(&self, name: &OsStr, from: &Self, original: &OsStr) -> io::Result<()> {
        let name = leaf(name)?;
        let original = leaf(original)?;
        // SAFETY: both directories and both strings are live. The source leaf is
        // used directly, without following a symlink.
        syscall(unsafe { libc::linkat(from.fd(), original.as_ptr(), self.fd(), name.as_ptr(), 0) })
    }

    pub fn set_link_times(&self, name: &OsStr, times: &[libc::timespec; 2]) -> io::Result<()> {
        let name = leaf(name)?;
        // SAFETY: the descriptor, string and timestamp array are live.
        syscall(unsafe {
            libc::utimensat(
                self.fd(),
                name.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
    }

    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let from = leaf(from)?;
        let to = leaf(to)?;
        // SAFETY: both names and the descriptor are live for the call.
        syscall(unsafe { libc::renameat(self.fd(), from.as_ptr(), self.fd(), to.as_ptr()) })
    }

    pub fn remove_owned_directory(
        &self,
        name: &OsStr,
        owned: &Directory,
        keep_empty: bool,
    ) -> io::Result<()> {
        let current =
            Self(self.open_at(name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?);
        let current_metadata = current.file().metadata()?;
        let owned_metadata = owned.file().metadata()?;
        if (current_metadata.dev(), current_metadata.ino())
            != (owned_metadata.dev(), owned_metadata.ino())
        {
            return Err(io::Error::other("directory was replaced before cleanup"));
        }
        current.remove_contents(current_metadata.dev())?;
        if !keep_empty {
            self.remove_empty_directory(name)?;
        }
        Ok(())
    }

    fn remove_empty_directory(&self, name: &OsStr) -> io::Result<()> {
        let name = leaf(name)?;
        // SAFETY: unlinkat with AT_REMOVEDIR can only remove an empty directory.
        syscall(unsafe { libc::unlinkat(self.fd(), name.as_ptr(), libc::AT_REMOVEDIR) })
    }

    fn remove_contents(&self, device: u64) -> io::Result<()> {
        if self.file().metadata()?.dev() != device {
            return Err(io::Error::other("refusing to remove a mounted directory"));
        }
        let entries = Entries::open(self)?;
        // SAFETY: entries owns an open DIR. readdir's pointer is used only until
        // its next call. Recursion reads from a separate DIR stream.
        while let Some(entry) = unsafe { libc::readdir(entries.0).as_ref() } {
            let name =
                OsStr::from_bytes(unsafe { CStr::from_ptr(entry.d_name.as_ptr()) }.to_bytes());
            if matches!(name.as_bytes(), b"." | b"..") {
                continue;
            }
            if matches!(entry.d_type, libc::DT_DIR | libc::DT_UNKNOWN) {
                match self.open_at(name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW) {
                    Ok(child) => {
                        Self(child).remove_contents(device)?;
                        self.remove_empty_directory(name)?;
                        continue;
                    }
                    Err(error)
                        if matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                }
            }
            if let Err(error) = self.unlink(name) {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(error);
                }
            }
        }
        // The caller's rmdir also detects any directory entries left unread.
        Ok(())
    }

    pub fn file(&self) -> &File {
        &self.0
    }
}

struct Entries(*mut libc::DIR);

impl Entries {
    fn open(directory: &Directory) -> io::Result<Self> {
        let fd = directory.file().try_clone()?.into_raw_fd();
        // SAFETY: fd is a newly owned directory descriptor. fdopendir takes
        // ownership only on success.
        let entries = unsafe { libc::fdopendir(fd) };
        if entries.is_null() {
            let error = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            Err(error)
        } else {
            Ok(Self(entries))
        }
    }
}

impl Drop for Entries {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the open DIR pointer.
        unsafe { libc::closedir(self.0) };
    }
}

pub fn leaf(name: &OsStr) -> io::Result<CString> {
    if !matches!(Path::new(name).components().next(), Some(Component::Normal(part)) if part == name)
    {
        return Err(io::Error::other(
            "expected a single destination path component",
        ));
    }
    Ok(CString::new(name.as_bytes())?)
}

pub fn syscall(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
