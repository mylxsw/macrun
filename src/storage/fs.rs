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
    let temp = CString::new(format!("storage-index-{}.tmp", uuid::Uuid::new_v4())).unwrap();
    let fd = open_at(dir, &temp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    let mut file = File::from(fd);
    let result = (|| {
        let mut writer = BoundedWrite {
            writer: BufWriter::with_capacity(64 * 1024, &mut file),
            remaining: super::MAX_INDEX_BYTES as usize,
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
