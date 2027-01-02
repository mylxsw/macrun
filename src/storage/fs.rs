//! Descriptor-relative traversal. A renamed or replaced path cannot turn a
//! directory entry into a symlink traversal.
use std::{
    ffi::{CStr, CString, OsStr, OsString},
    fs::File,
    io::{self, BufWriter, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::{Component, Path},
    ptr::NonNull,
};

pub(super) type Stat = libc::stat;

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(io::Error::other)
}

fn fd(raw: RawFd) -> io::Result<OwnedFd> {
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // A successful open returns a new file descriptor owned by the caller.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn open_at(dir: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    fd(unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    })
}

const DIRECTORY_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;

pub(super) fn open_root(path: &Path) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut parent = open_at(libc::AT_FDCWD, c"/", DIRECTORY_FLAGS)?;
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => parent = open_dir(parent.as_raw_fd(), name)?,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    Ok(parent)
}

pub(super) fn open_dir(parent: RawFd, name: &OsStr) -> io::Result<OwnedFd> {
    open_at(parent, &c_name(name)?, DIRECTORY_FLAGS)
}

fn stat(call: impl FnOnce(*mut Stat) -> libc::c_int) -> io::Result<Stat> {
    let mut info = std::mem::MaybeUninit::uninit();
    if call(info.as_mut_ptr()) != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

pub(super) fn stat_fd(dir: RawFd) -> io::Result<Stat> {
    stat(|out| unsafe { libc::fstat(dir, out) })
}

pub(super) fn stat_at(dir: RawFd, name: &OsStr) -> io::Result<Stat> {
    let name = c_name(name)?;
    stat(|out| unsafe { libc::fstatat(dir, name.as_ptr(), out, libc::AT_SYMLINK_NOFOLLOW) })
}

pub(super) fn disk(dir: RawFd) -> io::Result<(u64, u64)> {
    let mut data = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(dir, data.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let data = unsafe { data.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    let bytes = |blocks: libc::fsblkcnt_t| (blocks as u64).saturating_mul(data.f_frsize as u64);
    Ok((bytes(data.f_blocks), bytes(data.f_bavail)))
}

pub(super) fn directory(stat: &Stat) -> bool {
    stat.st_mode & libc::S_IFMT == libc::S_IFDIR
}

fn regular(stat: &Stat) -> bool {
    stat.st_mode & libc::S_IFMT == libc::S_IFREG
}

pub(super) fn read(dir: RawFd, name: &OsStr, limit: u64) -> io::Result<Vec<u8>> {
    let before = stat_at(dir, name)?;
    if !regular(&before) || before.st_size as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let fd = open_at(dir, &c_name(name)?, libc::O_RDONLY | libc::O_NONBLOCK)?;
    let stat = stat_fd(fd.as_raw_fd())?;
    if !regular(&stat) || identity(&before) != identity(&stat) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    File::from(fd).take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

struct BoundedWrite<W> {
    writer: W,
    remaining: usize,
}

impl<W: Write> Write for BoundedWrite<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::other("storage index exceeds its size limit"));
        }
        let written = self.writer.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

pub(super) fn write_index(dir: RawFd, name: &CStr, index: &super::Index) -> io::Result<()> {
    write_cache(dir, name, index, super::MAX_INDEX_BYTES as usize)
}

pub(super) fn write_cache(
    dir: RawFd,
    name: &CStr,
    index: &impl serde::Serialize,
    limit: usize,
) -> io::Result<()> {
    let temp = CString::new(format!("storage-index-{}.tmp", uuid::Uuid::new_v4())).unwrap();
    let fd = open_at(dir, &temp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    let mut file = File::from(fd);
    let result = (|| {
        let mut writer = BoundedWrite {
            writer: BufWriter::with_capacity(64 * 1024, &mut file),
            remaining: limit,
        };
        serde_json::to_writer(&mut writer, index)?;
        writer.flush()?;
        drop(writer);
        file.sync_all()?;
        if unsafe { libc::renameat(dir, temp.as_ptr(), dir, name.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fsync(dir) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if result.is_err() {
        unsafe { libc::unlinkat(dir, temp.as_ptr(), 0) };
    }
    result
}

#[allow(clippy::unnecessary_cast)]
pub(super) fn identity(stat: &Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

pub(super) struct Directory(NonNull<libc::DIR>);

// The stream has one owner. No other thread can operate on it concurrently.
unsafe impl Send for Directory {}

impl Directory {
    pub(super) fn new(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.into_raw_fd();
        let dir = unsafe { libc::fdopendir(raw) };
        if let Some(dir) = NonNull::new(dir) {
            Ok(Self(dir))
        } else {
            let error = io::Error::last_os_error();
            unsafe { libc::close(raw) };
            Err(error)
        }
    }

    pub(super) fn fd(&self) -> RawFd {
        unsafe { libc::dirfd(self.0.as_ptr()) }
    }

    pub(super) fn next(&mut self) -> io::Result<Option<OsString>> {
        // readdir uses a null return for both EOF and errors.
        #[cfg(target_os = "macos")]
        let errno = unsafe { libc::__error() };
        #[cfg(target_os = "linux")]
        let errno = unsafe { libc::__errno_location() };
        loop {
            unsafe { *errno = 0 };
            let entry = unsafe { libc::readdir(self.0.as_ptr()) };
            if entry.is_null() {
                let code = unsafe { *errno };
                return if code == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::from_raw_os_error(code))
                };
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                return Ok(Some(OsString::from_vec(name.to_vec())));
            }
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

pub(super) fn mkdir(dir: RawFd, name: &OsStr) -> io::Result<()> {
    let name = c_name(name)?;
    if unsafe { libc::mkdirat(dir, name.as_ptr(), 0o700) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn unlink(dir: RawFd, name: &OsStr, directory: bool) -> io::Result<()> {
    let name = c_name(name)?;
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    if unsafe { libc::unlinkat(dir, name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn sync(dir: RawFd) -> io::Result<()> {
    if unsafe { libc::fsync(dir) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Move one directory entry without following either endpoint or replacing the destination.
pub(super) fn rename(source: RawFd, name: &OsStr, dest: RawFd, new_name: &OsStr) -> io::Result<()> {
    let name = c_name(name)?;
    let new_name = c_name(new_name)?;
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            source,
            name.as_ptr(),
            dest,
            new_name.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            source,
            name.as_ptr(),
            dest,
            new_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn write_json<T: serde::Serialize>(
    dir: RawFd,
    name: &OsStr,
    value: &T,
    replace: bool,
) -> anyhow::Result<()> {
    let temp = OsString::from(format!(".storage-{}.tmp", uuid::Uuid::new_v4()));
    let fd = open_at(
        dir,
        &c_name(&temp)?,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )?;
    let mut file = File::from(fd);
    let result = (|| -> anyhow::Result<()> {
        serde_json::to_writer(&mut file, value)?;
        file.sync_all()?;
        if replace {
            let from = c_name(&temp)?;
            let to = c_name(name)?;
            if unsafe { libc::renameat(dir, from.as_ptr(), dir, to.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
        } else {
            rename(dir, &temp, dir, name)?;
        }
        sync(dir)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlink(dir, &temp, false);
    }
    result
}

pub(super) fn private_dir(parent: RawFd, name: &OsStr, create: bool) -> anyhow::Result<OwnedFd> {
    if create {
        match mkdir(parent, name) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let dir = open_dir(parent, name)?;
    let stat = stat_fd(dir.as_raw_fd())?;
    anyhow::ensure!(
        stat.st_uid == unsafe { libc::geteuid() } && stat.st_mode & 0o077 == 0,
        "storage directory must be private and owned by this user"
    );
    Ok(dir)
}

pub(super) fn open_file(parent: RawFd, name: &OsStr) -> io::Result<OwnedFd> {
    let fd = open_at(parent, &c_name(name)?, libc::O_RDONLY | libc::O_NONBLOCK)?;
    if !regular(&stat_fd(fd.as_raw_fd())?) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(fd)
}

pub(super) fn exclusive(fd: RawFd) -> io::Result<()> {
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}
