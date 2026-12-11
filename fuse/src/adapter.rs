//! Kernel operations and their translation to the TapeFs contract.
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::*;
use nix::libc;
use tape_rs::tapefs::{Attr, Backend, Res, TapeFs};

type DirectoryEntries = Vec<(String, FileType, u64)>;

pub(super) struct Adapter<B: Backend> {
    fs: TapeFs<B>,
    uid: u32,
    gid: u32,
    directories: Mutex<HashMap<u64, DirectoryEntries>>,
    next_directory: AtomicU64,
}

impl<B: Backend> Adapter<B> {
    pub(super) fn new(fs: TapeFs<B>) -> Self {
        Self {
            fs,
            // getuid/getgid 不带指针，也不修改进程身份。
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            directories: Mutex::new(HashMap::new()),
            next_directory: AtomicU64::new(1),
        }
    }

    fn attr(&self, a: Attr) -> FileAttr {
        FileAttr {
            ino: INodeNo(a.ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: a.atime,
            mtime: a.mtime,
            ctime: a.ctime,
            crtime: a.crtime,
            kind: if a.is_symlink {
                FileType::Symlink
            } else {
                kind(a.is_dir)
            },
            perm: if a.is_symlink {
                0o777
            } else {
                let base = if a.is_dir { 0o755 } else { 0o644 };
                if a.readonly { base & !0o222 } else { base }
            },
            nlink: if a.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

// Reject out-of-range kernel timestamps before chrono's infallible conversion.
fn ltfs_timestamp(time: SystemTime) -> Res<String> {
    let min = UNIX_EPOCH - Duration::from_secs(62_167_219_200);
    let max = UNIX_EPOCH + Duration::new(253_402_300_799, 999_999_999);
    if time < min || time > max {
        return Err(libc::EINVAL);
    }
    Ok(chrono::DateTime::<chrono::Utc>::from(time)
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
}

#[test]
fn ltfs_timestamp_bounds_do_not_panic() {
    let min = UNIX_EPOCH - Duration::from_secs(62_167_219_200);
    let max = UNIX_EPOCH + Duration::new(253_402_300_799, 999_999_999);
    assert_eq!(
        ltfs_timestamp(min).unwrap(),
        "0000-01-01T00:00:00.000000000Z"
    );
    assert_eq!(
        ltfs_timestamp(max).unwrap(),
        "9999-12-31T23:59:59.999999999Z"
    );
    assert_eq!(
        ltfs_timestamp(min - Duration::from_nanos(1)),
        Err(libc::EINVAL)
    );
    assert_eq!(
        ltfs_timestamp(max + Duration::from_nanos(1)),
        Err(libc::EINVAL)
    );
    assert_eq!(
        ltfs_timestamp(UNIX_EPOCH + Duration::from_secs(20_000_000_000_000)),
        Err(libc::EINVAL)
    );
}

fn kind(dir: bool) -> FileType {
    if dir {
        FileType::Directory
    } else {
        FileType::RegularFile
    }
}

fn name(s: &OsStr) -> Res<&str> {
    s.to_str().ok_or(libc::EINVAL)
}

fn empty(reply: ReplyEmpty, result: Res<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(Errno::from_i32(e)),
    }
}

fn xattr(reply: ReplyXattr, size: u32, result: Res<Vec<u8>>) {
    match result {
        Ok(v) if size == 0 => reply.size(v.len() as u32),
        Ok(v) if v.len() <= size as usize => reply.data(&v),
        Ok(_) => reply.error(Errno::ERANGE),
        Err(e) => reply.error(Errno::from_i32(e)),
    }
}

impl<B: Backend + 'static> Filesystem for Adapter<B> {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        // 不允许内核先截断、再剥掉 O_TRUNC；逻辑层必须知道这是整体替换。
        config
            .add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC)
            .map_err(|_| std::io::Error::other("内核不支持原子 O_TRUNC"))?;
        // 使用内核页缓存与默认 write-through，不协商异步 writeback-cache。
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEntry) {
        match name(n).and_then(|n| self.fs.lookup(parent.0, n)) {
            Ok(a) => reply.entry(&Duration::ZERO, &self.attr(a), Generation(0)),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.fs.getattr(ino.0) {
            Ok(a) => reply.attr(&Duration::ZERO, &self.attr(a)),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.fs.readlink(ino.0) {
            Ok(target) => reply.data(&target),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        _: Option<FileHandle>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        if crtime.is_some()
            || chgtime.is_some()
            || bkuptime.is_some()
            || flags.is_some()
            || (ctime.is_some()
                && mode.is_none()
                && uid.is_none()
                && gid.is_none()
                && size.is_none()
                && atime.is_none()
                && mtime.is_none())
        {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let now = SystemTime::now();
        let timestamp = |t| {
            ltfs_timestamp(match t {
                TimeOrNow::SpecificTime(t) => t,
                TimeOrNow::Now => now,
            })
        };
        let change = (|| -> Res<_> {
            Ok(tape_rs::ltfs::index::MetadataChange {
                readonly: mode.map(|m| m & 0o222 == 0),
                access_time: atime.map(timestamp).transpose()?,
                modify_time: mtime.map(timestamp).transpose()?,
            })
        })();
        let change = match change {
            Ok(change) => change,
            Err(e) => {
                reply.error(Errno::from_i32(e));
                return;
            }
        };
        if change.validate().is_err() {
            reply.error(Errno::EINVAL);
            return;
        }
        let result = (|| {
            if let Some(size) = size {
                self.fs.truncate(ino.0, size)?;
            }
            if !change.is_empty() {
                self.fs.change_metadata(ino.0, &change)?;
            }
            // LTFS ownership is supplied by the mount, not stored per inode.
            self.fs.getattr(ino.0)
        })();
        match result {
            Ok(a) => reply.attr(&Duration::ZERO, &self.attr(a)),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        match self.fs.open(ino.0, flags.0) {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        n: &OsStr,
        _: u32,
        _: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        match name(n).and_then(|n| self.fs.create(parent.0, n, flags & libc::O_EXCL != 0)) {
            Ok((a, fh)) => reply.created(
                &Duration::ZERO,
                &self.attr(a),
                Generation(0),
                FileHandle(fh),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.fs.read(fh.0, offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.fs.write(fh.0, offset, data) {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn flush(&self, _: &Request, _: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        empty(reply, self.fs.flush(fh.0));
    }

    fn fsync(&self, _: &Request, _: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        empty(reply, self.fs.fsync(fh.0));
    }

    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.fs.release(fh.0);
        reply.ok();
    }

    fn opendir(&self, _: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        let result = (|| {
            if !self.fs.getattr(ino.0)?.is_dir {
                return Err(libc::ENOTDIR);
            }
            let path = self.fs.path_of(ino.0)?;
            let parent = Path::new(&path)
                .parent()
                .and_then(Path::to_str)
                .filter(|p| !p.is_empty())
                .unwrap_or("/");
            let mut entries = vec![
                (".".into(), FileType::Directory, ino.0),
                (
                    "..".into(),
                    FileType::Directory,
                    self.fs.attr_of(parent)?.ino,
                ),
            ];
            for child in self.fs.readdir_typed(ino.0)? {
                let file_type = if child.is_dir {
                    FileType::Directory
                } else if child.is_symlink {
                    FileType::Symlink
                } else {
                    FileType::RegularFile
                };
                entries.push((child.name, file_type, child.ino));
            }
            Ok(entries)
        })();
        match result {
            Ok(entries) => {
                let fh = self.next_directory.fetch_add(1, Ordering::Relaxed);
                self.directories
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(fh, entries);
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn readdir(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        // 每个打开的目录保存一次快照，分页期间并发增删不会让 offset 跳过或重复条目。
        let directories = self.directories.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = directories.get(&fh.0) else {
            reply.error(Errno::EBADF);
            return;
        };
        for (i, (n, dir, ino)) in entries
            .iter()
            .enumerate()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        {
            if reply.add(INodeNo(*ino), (i + 1) as u64, *dir, n) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.directories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fh.0);
        reply.ok();
    }

    fn mkdir(&self, _: &Request, parent: INodeNo, n: &OsStr, _: u32, _: u32, reply: ReplyEntry) {
        match name(n).and_then(|n| self.fs.mkdir(parent.0, n)) {
            Ok(a) => reply.entry(&Duration::ZERO, &self.attr(a), Generation(0)),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn unlink(&self, _: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        empty(reply, name(n).and_then(|n| self.fs.unlink(parent.0, n)));
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        empty(reply, name(n).and_then(|n| self.fs.rmdir(parent.0, n)));
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        old: &OsStr,
        new_parent: INodeNo,
        new: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        if flags.bits() & !1 != 0 {
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        empty(
            reply,
            name(old).and_then(|old| {
                name(new).and_then(|new| {
                    self.fs
                        .rename(parent.0, old, new_parent.0, new, flags.bits() & 1 != 0)
                })
            }),
        );
    }

    fn fsyncdir(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        // unlink 本身同步等待墓碑落带，没有后台删除队列。
        reply.ok();
    }

    fn getxattr(&self, _: &Request, ino: INodeNo, n: &OsStr, size: u32, reply: ReplyXattr) {
        xattr(
            reply,
            size,
            name(n).and_then(|n| self.fs.getxattr(ino.0, n)),
        );
    }

    fn listxattr(&self, _: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        xattr(reply, size, self.fs.listxattr(ino.0));
    }

    fn setxattr(
        &self,
        _: &Request,
        ino: INodeNo,
        n: &OsStr,
        value: &[u8],
        flags: i32,
        position: u32,
        reply: ReplyEmpty,
    ) {
        let result = if position != 0 || flags < 0 {
            Err(libc::EINVAL)
        } else {
            name(n).and_then(|n| self.fs.change_xattr(ino.0, n, Some(value), flags as u32))
        };
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn removexattr(&self, _: &Request, ino: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        match name(n).and_then(|n| self.fs.change_xattr(ino.0, n, None, 0)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn link(&self, _: &Request, _: INodeNo, _: INodeNo, _: &OsStr, reply: ReplyEntry) {
        // LTFS没有共享inode硬链接表示；保留明确的不支持，不伪装成复制。
        reply.error(Errno::EOPNOTSUPP);
    }

    fn symlink(&self, _: &Request, parent: INodeNo, n: &OsStr, target: &Path, reply: ReplyEntry) {
        let result = name(n).and_then(|n| {
            let target = target.to_str().ok_or(libc::EINVAL)?;
            self.fs.symlink(parent.0, n, target)
        });
        match result {
            Ok(a) => reply.entry(&Duration::ZERO, &self.attr(a), Generation(0)),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }
}
