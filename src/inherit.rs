//! Complete filesystem inheritance. The caller owns registration and rollback.
//!
//! Before `snapshot`, pin donor HEAD and capture the donor index/Git state with
//! GIT_OPTIONAL_LOCKS=0. Refuse actual sparse/split indexes or normalize a private
//! copy with Git, never the donor index. Copy that stable index to the destination
//! and disable/rebuild fsmonitor, untracked and stat caches with Git before use.
//! Compare HEAD/index/Git state again alongside `verify_unchanged` before hooks.
//! Tracked target symlinks are excluded here: materialize them using Git afterward.

#[cfg(target_os = "macos")]
use std::ffi::CString;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Metadata},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

use crate::{directory::Directory, fsclone};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    links: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    target: Option<PathBuf>,
}

impl Entry {
    fn read(path: &Path) -> io::Result<Self> {
        Self::from_metadata(path, &fs::symlink_metadata(path)?)
    }

    fn from_metadata(path: &Path, m: &Metadata) -> io::Result<Self> {
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            size: m.size(),
            links: m.nlink(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
            target: if m.file_type().is_symlink() {
                Some(fs::read_link(path)?)
            } else {
                None
            },
        })
    }
}

/// Metadata-only mutation detection, deliberately not a transactional snapshot.
#[derive(Debug)]
pub struct Snapshot {
    donor: PathBuf,
    entries: BTreeMap<PathBuf, Entry>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub cow_files: usize,
    pub copied_files: usize,
    pub hardlinks: usize,
    pub skipped_special: Vec<PathBuf>,
    pub symlinks: Vec<PathBuf>,
    pub donor_links: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

pub fn snapshot(donor: &Path) -> Result<Snapshot, String> {
    let donor = fs::canonicalize(donor).map_err(|e| e.to_string())?;
    let mut entries = BTreeMap::new();
    scan(&donor, Path::new(""), &mut entries).map_err(|e| e.to_string())?;
    Ok(Snapshot { donor, entries })
}

fn scan(root: &Path, relative: &Path, entries: &mut BTreeMap<PathBuf, Entry>) -> io::Result<()> {
    let path = root.join(relative);
    let entry = Entry::read(&path)?;
    let directory = entry.mode as libc::mode_t & libc::S_IFMT == libc::S_IFDIR;
    entries.insert(relative.to_owned(), entry);
    if directory {
        if !relative.as_os_str().is_empty()
            && (fs::symlink_metadata(path.join(".git")).is_ok()
                || (path.join("HEAD").is_file()
                    && path.join("objects").is_dir()
                    && path.join("refs").is_dir()))
        {
            return Err(io::Error::other(format!(
                "nested repository: {}",
                relative.display()
            )));
        }
        for child in fs::read_dir(path)? {
            let child = child?;
            if relative.as_os_str().is_empty() && child.file_name() == ".git" {
                continue;
            }
            scan(root, &relative.join(child.file_name()), entries)?;
        }
    }
    Ok(())
}

pub fn verify_unchanged(before: &Snapshot) -> Result<(), String> {
    let after = snapshot(&before.donor)?;
    if before.entries != after.entries {
        return Err("donor filesystem changed during inheritance".into());
    }
    Ok(())
}

/// Destination must be newly registered and contain only its Git-created .git.
/// Any error requires caller-owned rollback. `target_symlinks` are raw relative
/// target-tree paths, not a lossy UTF-8 listing or a donor index interpretation.
pub fn materialize(
    before: &Snapshot,
    destination: &Path,
    root: &Directory,
    target_symlinks: &BTreeSet<PathBuf>,
    allow_copy: bool,
    allow_donor_links: bool,
) -> Result<Report, String> {
    if destination.starts_with(&before.donor) || before.donor.starts_with(destination) {
        return Err("inheritance destination and donor must be disjoint".into());
    }
    for item in fs::read_dir(destination).map_err(|e| e.to_string())? {
        if item.map_err(|e| e.to_string())?.file_name() != ".git" {
            return Err("inheritance destination is not empty apart from .git".into());
        }
    }
    // Check all inherited symlinks before any materialization. Resolve relative
    // links as they will behave at the destination, not in their original tree.
    let mut report = Report::default();
    for (relative, entry) in &before.entries {
        if target_symlinks.contains(relative) {
            continue;
        }
        if let Some(raw) = &entry.target {
            let target = destination.join(relative);
            let resolved = resolve_link_target(
                target.parent().unwrap().join(raw),
                destination,
                &before.donor,
            )
            .map_err(|e| format!("resolve symlink {}: {e}", relative.display()))?;
            if resolved.starts_with(&before.donor) {
                if !allow_donor_links {
                    return Err(format!(
                        "inherited symlink points into donor: {}",
                        relative.display()
                    ));
                }
                report.donor_links.push(relative.clone());
            }
        }
    }
    let mut hardlinks = BTreeMap::<(u64, u64), PathBuf>::new();
    let mut parent_cache = None;
    for (relative, entry) in &before.entries {
        if relative.as_os_str().is_empty() || covered_by_target_symlink(relative, target_symlinks) {
            continue;
        }
        let source = before.donor.join(relative);
        let metadata = fs::symlink_metadata(&source).map_err(|e| e.to_string())?;
        if Entry::from_metadata(&source, &metadata).map_err(|e| e.to_string())? != *entry {
            return Err(format!(
                "donor changed before copying {}",
                relative.display()
            ));
        }
        let parent = relative.parent().expect("snapshot path has a parent");
        let name = relative.file_name().expect("snapshot path has a leaf");
        if parent_cache
            .as_ref()
            .is_none_or(|(path, _)| *path != parent)
        {
            parent_cache = Some((
                parent,
                root.descendant(parent, false).map_err(|e| e.to_string())?,
            ));
        }
        let directory = &parent_cache.as_ref().expect("cached parent").1;
        let result = match entry.mode as libc::mode_t & libc::S_IFMT {
            libc::S_IFDIR => (|| {
                directory.mkdir(name)?;
                let child = directory.descendant(Path::new(name), false)?;
                preserve_backup_exclusion(&source, &child)
            })(),
            libc::S_IFREG => inherit_regular(
                root,
                directory,
                name,
                &source,
                relative,
                &metadata,
                &mut hardlinks,
                allow_copy,
                &mut report,
            ),
            libc::S_IFLNK => (|| {
                let link = entry.target.as_ref().expect("snapshot link has a target");
                directory.symlink(name, link.as_os_str().as_bytes())?;
                directory.set_link_times(name, &timestamps(&metadata))?;
                report.symlinks.push(relative.to_path_buf());
                Ok(())
            })(),
            _ => {
                report.skipped_special.push(relative.to_path_buf());
                Ok(())
            }
        };
        result.map_err(|e| format!("inherit {}: {e}", relative.display()))?;
    }
    report.warnings.push(
        "directory/symlink ACLs and xattrs are not copied except macOS directory backup exclusions; platform metadata may differ".into(),
    );
    #[cfg(target_os = "linux")]
    report
        .warnings
        .push("FICLONE preserves data extents only; file ACLs and xattrs are not copied".into());
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn inherit_regular(
    root: &Directory,
    directory: &Directory,
    name: &std::ffi::OsStr,
    source: &Path,
    relative: &Path,
    metadata: &Metadata,
    hardlinks: &mut BTreeMap<(u64, u64), PathBuf>,
    allow_copy: bool,
    report: &mut Report,
) -> io::Result<()> {
    let identity = (metadata.dev(), metadata.ino());
    if let Some(first) = hardlinks.get(&identity) {
        let original_parent =
            root.descendant(first.parent().expect("snapshot path has a parent"), false)?;
        directory.hardlink(
            name,
            &original_parent,
            first.file_name().expect("snapshot path has a leaf"),
        )?;
        report.hardlinks += 1;
        return Ok(());
    }
    match fsclone::clone_at(source, directory, name) {
        Ok(cloned) => {
            preserve_metadata(&cloned.file, metadata, cloned.metadata.as_ref())?;
            report.cow_files += 1;
        }
        Err(error) if allow_copy => {
            let mut output = directory
                .open_at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
                .map_err(|copy| io::Error::other(format!("{error}; copy: {copy}")))?;
            io::copy(&mut fsclone::open_source(source)?, &mut output)?;
            report.copied_files += 1;
            report.warnings.push(format!(
                "physical copy {}: sparse layout and extended metadata may differ",
                relative.display()
            ));
            preserve_metadata(&output, metadata, None)?;
        }
        Err(error) => return Err(error),
    }
    if metadata.nlink() > 1 {
        hardlinks.insert(identity, relative.to_path_buf());
    }
    Ok(())
}

fn covered_by_target_symlink(path: &Path, links: &BTreeSet<PathBuf>) -> bool {
    path.ancestors().any(|prefix| links.contains(prefix))
}

/// Finalize directories only after the caller has materialized target-owned
/// symlinks. This preserves read-only modes and donor timestamps without
/// letting later entry creation disturb them.
pub fn finalize_directories(
    before: &Snapshot,
    destination: &Directory,
    target_symlinks: &BTreeSet<PathBuf>,
) -> Result<(), String> {
    for (relative, entry) in before.entries.iter().rev() {
        if entry.mode as libc::mode_t & libc::S_IFMT == libc::S_IFDIR
            && !covered_by_target_symlink(relative, target_symlinks)
        {
            let metadata =
                fs::symlink_metadata(before.donor.join(relative)).map_err(|e| e.to_string())?;
            let directory = destination
                .descendant(relative, false)
                .map_err(|e| e.to_string())?;
            preserve_metadata(directory.file(), &metadata, None).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn preserve_metadata(
    target: &File,
    source: &Metadata,
    cloned: Option<&Metadata>,
) -> io::Result<()> {
    let mode = source.mode() & 0o1777;
    if cloned.is_none_or(|current| current.mode() & 0o7777 != mode) {
        target.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    // APFS copies both timestamps. The metadata used to validate the opened
    // clone also tells us whether it needs a write.
    if cloned.is_some_and(|current| {
        (
            current.atime(),
            current.atime_nsec(),
            current.mtime(),
            current.mtime_nsec(),
        ) == (
            source.atime(),
            source.atime_nsec(),
            source.mtime(),
            source.mtime_nsec(),
        )
    }) {
        return Ok(());
    }
    let times = timestamps(source);
    // SAFETY: the descriptor and two-element timestamp array are live.
    crate::directory::syscall(unsafe {
        libc::futimens(std::os::fd::AsRawFd::as_raw_fd(target), times.as_ptr())
    })
}

fn timestamps(metadata: &Metadata) -> [libc::timespec; 2] {
    [
        libc::timespec {
            tv_sec: metadata.atime(),
            tv_nsec: metadata.atime_nsec() as _,
        },
        libc::timespec {
            tv_sec: metadata.mtime(),
            tv_nsec: metadata.mtime_nsec() as _,
        },
    ]
}

// Canonicalize existing prefixes, retaining dangling suffixes. Resolves each
// symlink before processing '..', unlike lexical normalization of the whole path.
fn resolve_link_target(path: PathBuf, destination: &Path, donor: &Path) -> io::Result<PathBuf> {
    fn walk(
        path: &Path,
        budget: &mut usize,
        destination: &Path,
        donor: &Path,
    ) -> io::Result<PathBuf> {
        let mut resolved = PathBuf::new();
        for component in path.components() {
            match component {
                Component::RootDir => resolved.push("/"),
                Component::CurDir => (),
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(part) => {
                    resolved.push(part);
                    let lookup = match resolved.strip_prefix(destination) {
                        Ok(relative) => donor.join(relative),
                        Err(_) => resolved.clone(),
                    };
                    match fs::symlink_metadata(&lookup) {
                        Ok(m) if m.file_type().is_symlink() => {
                            if *budget == 0 {
                                return Err(io::Error::other("symlink resolution loop"));
                            }
                            *budget -= 1;
                            let raw = fs::read_link(&lookup)?;
                            resolved.pop();
                            resolved = walk(&resolved.join(raw), budget, destination, donor)?;
                        }
                        Ok(_) => (),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                        Err(e) => return Err(e),
                    }
                }
                Component::Prefix(_) => unreachable!("Unix paths"),
            }
        }
        Ok(resolved)
    }
    walk(&path, &mut 40, destination, donor)
}

// Preserve existing backup intent before materializing descendants. This is
// metadata propagation only: Ramiz never decides which folders are disposable.
#[cfg(target_os = "macos")]
fn preserve_backup_exclusion(source: &Path, target: &Directory) -> io::Result<()> {
    let name = c"com.apple.metadata:com_apple_backup_excludeItem";
    let source = CString::new(source.as_os_str().as_bytes())?;
    // SAFETY: strings/buffers remain alive; NOFOLLOW prevents symlink traversal.
    let size = unsafe {
        libc::getxattr(
            source.as_ptr(),
            name.as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if size < 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ENOATTR) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let mut value = vec![0u8; size as usize];
    let read = unsafe {
        libc::getxattr(
            source.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if read != size {
        return Err(io::Error::other(
            "backup exclusion changed during inheritance",
        ));
    }
    if unsafe {
        libc::fsetxattr(
            target.fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn preserve_backup_exclusion(_source: &Path, _target: &Directory) -> io::Result<()> {
    Ok(())
}
