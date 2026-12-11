use super::*;

#[test]
fn upload_uses_the_opened_file_when_its_cache_path_is_replaced() {
    let root = std::env::temp_dir().join(format!("tapefs-upload-fd-{}", uuid::Uuid::new_v4()));
    eprintln!("tapefs_upload_fd_workspace={}", root.display());
    let fs = TapeFs::new(MemBackend::default(), root.clone()).unwrap();
    let (attr, writer) = fs.create(ROOT_INO, "file", true).unwrap();
    fs.write(writer, 0, b"original bytes").unwrap();
    let data = fs.cached(attr.ino).unwrap();
    std::fs::rename(&data.cache, data.cache.with_file_name("original-held")).unwrap();
    std::fs::write(&data.cache, b"foreign bytes").unwrap();
    fs.fsync(writer).unwrap();
    assert_eq!(
        lock(&fs.backend().state).committed["/file"],
        b"original bytes"
    );
    assert_eq!(fs.read(writer, 0, 100).unwrap(), b"original bytes");
    let foreign = data.cache.clone();
    fs.release(writer);
    drop(data);
    drop(fs);
    assert_eq!(std::fs::read(foreign).unwrap(), b"foreign bytes");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn unconfirmed_bytes_survive_release_and_filesystem_drop() {
    for case in ["flush-error", "fsync-error", "unflushed", "staged"] {
        let root = std::env::temp_dir().join(format!("tapefs-dirty-{}", uuid::Uuid::new_v4()));
        let t = TapeFs::new(MemBackend::default(), root.clone()).unwrap();
        eprintln!("tapefs_dirty_cache_workspace={}", root.display());
        let bytes = b"unconfirmed original bytes";
        std::fs::write(root.join("expected"), bytes).unwrap();
        let (attr, fh) = t.create(ROOT_INO, "unconfirmed", true).unwrap();
        t.write(fh, 0, bytes).unwrap();
        let cache = t.cached(attr.ino).unwrap().cache.clone();
        match case {
            "flush-error" => {
                lock(&t.backend().state)
                    .staged
                    .insert("/unconfirmed".into(), b"foreign stage".to_vec());
                assert_eq!(t.flush(fh), Err(libc::EBUSY));
            }
            "fsync-error" => {
                lock(&t.backend().state).drop_waits = true;
                assert_eq!(t.fsync(fh), Err(libc::EIO));
            }
            "staged" => t.flush(fh).unwrap(),
            _ => {}
        }
        t.release(fh);
        assert!(
            cache.is_file(),
            "release must retain unconfirmed bytes: {case}"
        );
        drop(t);
        assert_eq!(
            std::fs::read(&cache).unwrap(),
            bytes,
            "unmount must retain unconfirmed bytes: {case}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn confirmed_and_readonly_cache_cleanup_remains_complete() {
    for case in ["direct", "closed-staged-sync", "read"] {
        let root = std::env::temp_dir().join(format!("tapefs-dirty-{}", uuid::Uuid::new_v4()));
        let t = TapeFs::new(MemBackend::default(), root.clone()).unwrap();
        let directory = t.cache_dir.clone();
        let bytes = b"archived bytes";
        if case == "read" {
            lock(&t.backend().state)
                .committed
                .insert("/file".into(), bytes.to_vec());
            let attr = t.lookup(ROOT_INO, "file").unwrap();
            let fh = t.open(attr.ino, libc::O_RDONLY).unwrap();
            assert_eq!(t.read(fh, 0, 100).unwrap(), bytes);
            t.release(fh);
        } else {
            let (_, fh) = t.create(ROOT_INO, "file", true).unwrap();
            t.write(fh, 0, bytes).unwrap();
            if case == "direct" {
                t.fsync(fh).unwrap();
                t.release(fh);
            } else {
                t.flush(fh).unwrap();
                t.release(fh);
                t.change_xattr(ROOT_INO, "user.ltfs.sync", Some(b""), 1)
                    .unwrap();
            }
        }
        drop(t);
        assert!(
            !directory.exists(),
            "confirmed data must not leak cache directories: {case}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn cache_cleanup_uses_original_directory_and_never_recursively_removes_foreign_files() {
    let root = std::env::temp_dir().join(format!("tapefs-dirty-{}", uuid::Uuid::new_v4()));
    let t = TapeFs::new(MemBackend::default(), root.clone()).unwrap();
    let (attr, fh) = t.create(ROOT_INO, "file", true).unwrap();
    t.write(fh, 0, b"archived bytes").unwrap();
    t.fsync(fh).unwrap();
    let cache = t.cached(attr.ino).unwrap().cache.clone();
    let directory = t.cache_dir.clone();
    let held = root.join("held");
    std::fs::rename(&directory, &held).unwrap();
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(&cache, b"foreign same-name bytes").unwrap();
    std::fs::write(directory.join("foreign"), b"foreign extra bytes").unwrap();
    t.release(fh);
    drop(t);
    assert!(!held.join(cache.file_name().unwrap()).exists());
    assert_eq!(std::fs::read(&cache).unwrap(), b"foreign same-name bytes");
    assert_eq!(
        std::fs::read(directory.join("foreign")).unwrap(),
        b"foreign extra bytes"
    );
    std::fs::remove_dir_all(root).unwrap();
}

fn fs(name: &str) -> TapeFs<MemBackend> {
    let dir = std::env::temp_dir().join(format!("tapefs-{}-{}", name, std::process::id()));
    TapeFs::new(MemBackend::default(), dir).unwrap()
}

fn write_file(t: &TapeFs<MemBackend>, parent: u64, name: &str, data: &[u8]) -> u64 {
    let (_, fh) = t.create(parent, name, false).unwrap();
    assert_eq!(t.write(fh, 0, data).unwrap() as usize, data.len());
    fh
}

#[test]
fn directory_types_avoid_per_entry_stats_and_resolve_unknown_types() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Listing {
        unknown_type: bool,
        failure: Option<i32>,
        stats: AtomicUsize,
    }
    impl Backend for Listing {
        fn list_dir(&self, _: &str) -> Res<Option<DirectoryListing>> {
            Ok(Some(DirectoryListing {
                version: None,
                entries: (0..1000)
                    .map(|i| DirItem {
                        version: None,
                        name: format!("f{i:04}"),
                        is_dir: false,
                        is_symlink: (!self.unknown_type).then_some(i == 0),
                        state: "committed".into(),
                        committed_length: Some(1),
                        staged_length: None,
                    })
                    .collect(),
            }))
        }
        fn stat(&self, p: &str) -> Res<Option<PathStat>> {
            self.stats.fetch_add(1, Ordering::Relaxed);
            if let Some(e) = self.failure {
                return Err(e);
            }
            Ok(Some(PathStat {
                state: "committed".into(),
                length: 1,
                current: Some(crate::client::FileStat {
                    length: 1,
                    generation: Some(1),
                    round: Some(1),
                    barcode: "TEST".into(),
                    sha256: String::new(),
                    version: crate::client::FileVersion::Raft {
                        round: 1,
                        sequence: 1,
                    },
                    metadata: serde_json::json!({"kind": if p == "/f0000" { "symlink" } else { "file" }, "symlink": "target"}),
                }),
            }))
        }
        fn fetch(&self, _: &str, _: &mut File) -> Res<u64> {
            Err(libc::EIO)
        }
        fn upload(&self, _: &str, _: &Path, _: &mut UploadState, _: bool) -> Res<UploadOutcome> {
            Err(libc::EIO)
        }
        fn delete(&self, _: &str) -> Res<()> {
            Err(libc::EIO)
        }
    }
    for (unknown_type, failure) in [
        (false, Some(libc::EIO)),
        (true, None),
        (true, Some(libc::ENOENT)),
        (true, Some(libc::EIO)),
    ] {
        let dir = std::env::temp_dir().join(format!("typed-dir-{}", uuid::Uuid::new_v4()));
        let t = TapeFs::new(
            Listing {
                unknown_type,
                failure,
                stats: AtomicUsize::new(0),
            },
            dir.clone(),
        )
        .unwrap();
        let result = t.readdir_typed(ROOT_INO);
        if unknown_type && failure == Some(libc::EIO) {
            assert!(matches!(result, Err(libc::EIO)));
        } else {
            let entries = result.unwrap();
            if unknown_type && failure == Some(libc::ENOENT) {
                assert!(entries.is_empty());
            } else {
                assert_eq!(entries.len(), 1000);
                assert_eq!(entries.iter().filter(|e| e.is_symlink).count(), 1);
                assert_eq!(entries[0].name, "f0000");
            }
        }
        assert_eq!(
            t.backend().stats.load(Ordering::Relaxed),
            if unknown_type {
                if failure == Some(libc::EIO) { 1 } else { 1000 }
            } else {
                0
            }
        );
        drop(t);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn virtual_sync_covers_open_and_closed_writers_and_stays_virtual() {
    let t = fs("virtual-sync");
    let a = write_file(&t, ROOT_INO, "open", b"open data");
    let b = write_file(&t, ROOT_INO, "closed", b"closed data");
    t.flush(b).unwrap();
    t.release(b);
    t.change_xattr(ROOT_INO, "user.ltfs.sync", Some(b""), 1)
        .unwrap();
    assert!(lock(&t.pending).is_empty());
    assert_eq!(lock(&t.backend().state).committed["/open"], b"open data");
    assert_eq!(
        lock(&t.backend().state).committed["/closed"],
        b"closed data"
    );
    assert_eq!(t.getxattr(ROOT_INO, "user.ltfs.sync"), Err(libc::ENODATA));
    assert!(
        !t.listxattr(ROOT_INO)
            .unwrap()
            .split(|b| *b == 0)
            .any(|n| n == b"user.ltfs.sync")
    );
    let ino = t.lookup(ROOT_INO, "open").unwrap().ino;
    assert_eq!(
        t.change_xattr(ino, "user.ltfs.sync", Some(b"1"), 0),
        Err(libc::EACCES)
    );
    assert_eq!(
        t.change_xattr(ROOT_INO, "user.ltfs.sync", None, 0),
        Err(libc::EPERM)
    );
    assert_eq!(
        t.change_xattr(ROOT_INO, "user.ltfs.sync", Some(b"1"), 3),
        Err(libc::EINVAL)
    );
    t.write(a, 0, b"updated").unwrap();
    t.change_xattr(ROOT_INO, "user.ltfs.sync", Some(b"any value"), 2)
        .unwrap();
    assert!(lock(&t.backend().state).xattrs.is_empty());
    t.release(a);
}

#[test]
fn virtual_sync_does_not_acknowledge_lost_or_replaced_staging() {
    let t = fs("virtual-sync-failed");
    let h = write_file(&t, ROOT_INO, "lost", b"mine");
    t.flush(h).unwrap();
    t.release(h);
    lock(&t.backend().state).staged.clear();
    lock(&t.backend().state)
        .committed
        .insert("/lost".into(), b"other".to_vec());
    assert_eq!(
        t.change_xattr(ROOT_INO, "user.ltfs.sync", Some(b"1"), 0),
        Err(libc::EIO)
    );
    assert!(!lock(&t.pending).is_empty());
}

/// FC04：close 之后本挂载仍可读暂存内容；fsync 返回 0 才已提交。
#[test]
fn close_stages_and_fsync_commits() {
    let t = fs("fc04");
    let fh = write_file(&t, ROOT_INO, "a.bin", b"hello");
    t.flush(fh).unwrap();
    t.release(fh);
    let a = t.lookup(ROOT_INO, "a.bin").unwrap();
    assert_eq!(a.size, 5);
    assert_eq!(t.getxattr(a.ino, "user.tape.state").unwrap(), b"staged");
    let local = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(local, 0, 100).unwrap(), b"hello");
    t.release(local);
    t.backend().commit_all();
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(r, 1, 100).unwrap(), b"ello");
    t.release(r);

    // fsync：上传并等落带
    let fh = write_file(&t, ROOT_INO, "b.bin", b"durable");
    t.fsync(fh).unwrap();
    assert_eq!(
        lock(&t.backend().state)
            .committed
            .get("/b.bin")
            .map(|v| v.as_slice()),
        Some(&b"durable"[..])
    );
    // fsync 之后再写，close 时作为新版本整体上传
    t.write(fh, 7, b"!").unwrap();
    t.flush(fh).unwrap();
    t.release(fh);
    assert_eq!(
        lock(&t.backend().state)
            .staged
            .get("/b.bin")
            .map(|v| v.as_slice()),
        Some(&b"durable!"[..])
    );
}

/// close 已暂存后再 fsync：等那次上传落带并按哈希确认；暂存作废则 EIO。
#[test]
fn fsync_after_close_waits_for_the_staged_upload() {
    let t = fs("fsync-after");
    let fh = write_file(&t, ROOT_INO, "c.bin", b"abc");
    t.flush(fh).unwrap();
    std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            t.backend().commit_all();
        });
        t.fsync(fh).unwrap();
    });
    t.release(fh);

    let mut t = fs("fsync-lost");
    t.commit_timeout = Duration::from_millis(500);
    let fh = write_file(&t, ROOT_INO, "d.bin", b"xyz");
    t.flush(fh).unwrap();
    lock(&t.backend().state).staged.clear();
    assert_eq!(t.fsync(fh), Err(libc::EIO), "暂存作废");
}

#[test]
fn random_writes_multiple_writers_and_resize_share_content() {
    let t = fs("le-writes");
    let w = write_file(&t, ROOT_INO, "a", b"12345");
    t.fsync(w).unwrap();
    t.release(w);
    let a = t.lookup(ROOT_INO, "a").unwrap();
    let first = t.open(a.ino, libc::O_RDWR).unwrap();
    let second = t.open(a.ino, libc::O_WRONLY).unwrap();
    t.write(first, 1, b"XX").unwrap();
    assert_eq!(t.read(first, 0, 100).unwrap(), b"1XX45");
    t.release(first);
    t.write(second, 7, b"Z").unwrap();
    assert_eq!(t.getattr(a.ino).unwrap().size, 8);
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"1XX45\0\0Z");
    t.truncate(a.ino, 3).unwrap();
    t.truncate(a.ino, 6).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"1XX\0\0\0");
    t.fsync(second).unwrap();
    t.release(second);
    t.release(r);
    assert_eq!(lock(&t.backend().state).committed["/a"], b"1XX\0\0\0");
    t.truncate(a.ino, 2).unwrap();
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"1X");
    t.release(r);
}

/// 只创建：O_EXCL 遇到已有文件 EEXIST。
#[test]
fn exclusive_create() {
    let t = fs("excl");
    let fh = write_file(&t, ROOT_INO, "a", b"1");
    t.fsync(fh).unwrap();
    t.release(fh);
    assert_eq!(t.create(ROOT_INO, "a", true).err(), Some(libc::EEXIST));
    assert!(t.create(ROOT_INO, "b", true).is_ok());
}

#[test]
fn uncertain_rename_blocks_old_path_uploads() {
    struct LostReply(MemBackend);
    impl Backend for LostReply {
        fn stat(&self, p: &str) -> Res<Option<PathStat>> {
            self.0.stat(p)
        }
        fn list_dir(&self, p: &str) -> Res<Option<DirectoryListing>> {
            self.0.list_dir(p)
        }
        fn fetch(&self, p: &str, f: &mut File) -> Res<u64> {
            self.0.fetch(p, f)
        }
        fn upload(
            &self,
            p: &str,
            f: &Path,
            new: &mut UploadState,
            wait: bool,
        ) -> Res<UploadOutcome> {
            self.0.upload(p, f, new, wait)
        }
        fn delete(&self, p: &str) -> Res<()> {
            self.0.delete(p)
        }
        fn rename(&self, a: &str, b: &str, n: bool) -> Res<()> {
            self.0.rename(a, b, n)?;
            Err(libc::EIO)
        }
    }
    let t = TapeFs::new(
        LostReply(MemBackend::default()),
        std::env::temp_dir().join(format!("rename-lost-{}", uuid::Uuid::new_v4())),
    )
    .unwrap();
    let (_, fh) = t.create(ROOT_INO, "old", true).unwrap();
    t.write(fh, 0, b"data").unwrap();
    assert_eq!(
        t.rename(ROOT_INO, "old", ROOT_INO, "new", false),
        Err(libc::EIO)
    );
    // VFS resolves root attributes before SETXATTR reaches user.ltfs.sync.
    assert!(t.getattr(ROOT_INO).unwrap().is_dir);
    assert_eq!(t.getattr(t.ino_of("/old")).err(), Some(libc::EIO));
    assert_eq!(t.write(fh, 0, b"bad!"), Err(libc::EIO));
    assert_eq!(t.fsync(fh), Err(libc::EIO));
    assert_eq!(t.flush(fh), Err(libc::EIO));
    assert_eq!(t.mkdir(ROOT_INO, "another").err(), Some(libc::EIO));
    assert!(t.backend.stat("/old").unwrap().is_none());
    assert!(t.backend.stat("/new").unwrap().is_some());
    assert_eq!(t.read(fh, 0, 4).unwrap(), b"data");
    t.release(fh);
}

#[test]
fn uncertain_xattr_blocks_further_uploads() {
    struct LostReply(MemBackend);
    impl Backend for LostReply {
        fn stat(&self, p: &str) -> Res<Option<PathStat>> {
            self.0.stat(p)
        }
        fn list_dir(&self, p: &str) -> Res<Option<DirectoryListing>> {
            self.0.list_dir(p)
        }
        fn fetch(&self, p: &str, f: &mut File) -> Res<u64> {
            self.0.fetch(p, f)
        }
        fn upload(
            &self,
            p: &str,
            f: &Path,
            new: &mut UploadState,
            wait: bool,
        ) -> Res<UploadOutcome> {
            self.0.upload(p, f, new, wait)
        }
        fn delete(&self, p: &str) -> Res<()> {
            self.0.delete(p)
        }
        fn change_xattr(&self, _p: &str, _n: &str, _v: Option<&[u8]>, _flags: u32) -> Res<()> {
            Err(libc::EIO)
        }
    }
    let t = TapeFs::new(
        LostReply(MemBackend::default()),
        std::env::temp_dir().join(format!("xattr-lost-{}", uuid::Uuid::new_v4())),
    )
    .unwrap();
    let (attr, fh) = t.create(ROOT_INO, "old", true).unwrap();
    t.write(fh, 0, b"data").unwrap();
    assert_eq!(
        t.change_xattr(attr.ino, "user.test", Some(b"value"), 0),
        Err(libc::EIO)
    );
    assert_eq!(t.write(fh, 0, b"bad!"), Err(libc::EIO));
    assert_eq!(t.fsync(fh), Err(libc::EIO));
    assert_eq!(t.flush(fh), Err(libc::EIO));
    assert_eq!(t.mkdir(ROOT_INO, "another").err(), Some(libc::EIO));
    assert!(t.backend.stat("/old").unwrap().is_some());
    assert_eq!(t.read(fh, 0, 4).unwrap(), b"data");
    t.release(fh);
}

#[test]
fn rename_preserves_open_writers_readers_and_directory_inodes() {
    let t = fs("rename-open");
    let d = t.mkdir(ROOT_INO, "source").unwrap();
    let empty = t.mkdir(d.ino, "empty").unwrap();
    let writer = write_file(&t, d.ino, "file", b"original");
    let ino = t.lookup(d.ino, "file").unwrap().ino;
    t.rename(ROOT_INO, "source", ROOT_INO, "moved", false)
        .unwrap();
    assert_eq!(t.lookup(ROOT_INO, "moved").unwrap().ino, d.ino);
    assert_eq!(t.path_of(empty.ino).unwrap(), "/moved/empty");
    assert_eq!(t.lookup(d.ino, "file").unwrap().ino, ino);
    t.write(writer, 0, b"changed!").unwrap();
    t.fsync(writer).unwrap();
    assert!(
        !lock(&t.backend().state)
            .committed
            .contains_key("/source/file")
    );
    assert_eq!(
        lock(&t.backend().state).committed["/moved/file"],
        b"changed!"
    );
    let target_writer = write_file(&t, ROOT_INO, "target", b"old data");
    t.fsync(target_writer).unwrap();
    let target_ino = t.lookup(ROOT_INO, "target").unwrap().ino;
    let reader = t.open(target_ino, libc::O_RDONLY).unwrap();
    assert_eq!(
        t.rename(d.ino, "file", ROOT_INO, "target", true),
        Err(libc::EEXIST)
    );
    t.rename(d.ino, "file", ROOT_INO, "target", false).unwrap();
    assert_eq!(t.lookup(ROOT_INO, "target").unwrap().ino, ino);
    t.write(target_writer, 0, b"detached").unwrap();
    t.fsync(target_writer).unwrap();
    t.flush(target_writer).unwrap();
    assert_eq!(t.read(reader, 0, 8).unwrap(), b"detached");
    assert_eq!(lock(&t.backend().state).committed["/target"], b"changed!");
    t.write(writer, 0, b"new name").unwrap();
    t.fsync(writer).unwrap();
    assert_eq!(lock(&t.backend().state).committed["/target"], b"new name");
    for fh in [writer, target_writer, reader] {
        t.release(fh);
    }
}

/// FC11：目录交给后端保存，rmdir 只对空目录。
#[test]
fn directories_and_rename() {
    let t = fs("dirs");
    let d = t.mkdir(ROOT_INO, "d").unwrap();
    assert_eq!(t.mkdir(ROOT_INO, "d").err(), Some(libc::EEXIST));
    assert!(t.readdir(d.ino).unwrap().is_empty());
    let fh = write_file(&t, d.ino, "f", b"z");
    // 写着的文件在列举里可见
    assert_eq!(
        t.readdir(d.ino)
            .unwrap()
            .iter()
            .map(|e| e.0.as_str())
            .collect::<Vec<_>>(),
        vec!["f"]
    );
    assert_eq!(t.rmdir(ROOT_INO, "d"), Err(libc::ENOTEMPTY));
    t.fsync(fh).unwrap();
    t.release(fh);
    // 服务端也有了这个目录
    let names: Vec<_> = t
        .readdir(ROOT_INO)
        .unwrap()
        .into_iter()
        .map(|e| (e.0, e.1))
        .collect();
    assert_eq!(names, vec![("d".to_string(), true)]);
    let e = t.mkdir(d.ino, "empty").unwrap();
    assert_eq!(t.lookup(d.ino, "empty").unwrap().ino, e.ino);
    t.rmdir(d.ino, "empty").unwrap();
    assert_eq!(t.lookup(d.ino, "empty").err(), Some(libc::ENOENT));
    assert_eq!(
        t.rename(ROOT_INO, "absent", ROOT_INO, "new", false),
        Err(libc::ENOENT)
    );
    // 根目录下的墓碑与 lost+found 不出现
    lock(&t.backend().state)
        .committed
        .insert("/.tapers/deleted/ab".into(), Vec::new());
    assert!(
        t.readdir(ROOT_INO)
            .unwrap()
            .iter()
            .all(|e| e.0 != ".tapers")
    );
}

#[test]
fn unlink_rules() {
    let t = fs("unlink");
    let fh = write_file(&t, ROOT_INO, "a", b"1");
    assert_eq!(t.unlink(ROOT_INO, "a"), Err(libc::EBUSY), "正在写");
    t.fsync(fh).unwrap();
    t.release(fh);
    t.unlink(ROOT_INO, "a").unwrap();
    assert_eq!(t.lookup(ROOT_INO, "a").err(), Some(libc::ENOENT));
    assert_eq!(t.unlink(ROOT_INO, "a"), Err(libc::ENOENT));
}

#[test]
fn readers_share_overwrite_but_unlink_recreate_has_new_inode() {
    let t = fs("read-snapshot");
    let w = write_file(&t, ROOT_INO, "a", b"old");
    t.fsync(w).unwrap();
    t.release(w);
    let a = t.lookup(ROOT_INO, "a").unwrap();
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    let w = t.open(a.ino, libc::O_WRONLY | libc::O_TRUNC).unwrap();
    t.write(w, 0, b"new").unwrap();
    t.fsync(w).unwrap();
    t.release(w);
    t.unlink(ROOT_INO, "a").unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"new");
    let w = write_file(&t, ROOT_INO, "a", b"reborn");
    t.fsync(w).unwrap();
    t.release(w);
    let new = t.lookup(ROOT_INO, "a").unwrap();
    assert_ne!(new.ino, a.ino);
    assert_eq!(
        t.getxattr(a.ino, "user.tape.sha256").unwrap(),
        sha_hex(b"new").as_bytes()
    );
    assert_eq!(t.getattr(a.ino).unwrap().size, 3);
    assert_eq!(t.read(r, 0, 100).unwrap(), b"new");
    t.release(r);
}

#[test]
fn local_writer_is_visible_before_upload_and_truncates_existing_readers() {
    let t = fs("local-visibility");
    let w = write_file(&t, ROOT_INO, "a", b"before close");
    let a = t.lookup(ROOT_INO, "a").unwrap();
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"before close");
    assert_eq!(t.getxattr(a.ino, "user.tape.state").unwrap(), b"local");
    t.fsync(w).unwrap();
    t.release(w);
    let w = t.open(a.ino, libc::O_WRONLY | libc::O_TRUNC).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"");
    assert_eq!(t.getattr(a.ino).unwrap().size, 0);
    t.write(w, 0, b"short").unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"short");
    t.fsync(w).unwrap();
    t.release(w);
    t.release(r);
}

struct IdentityBackend {
    inner: MemBackend,
    version: Mutex<crate::client::FileVersion>,
    after_fetch: Mutex<Option<crate::client::FileVersion>>,
    after_child_stat: Mutex<Option<crate::client::FileVersion>>,
}
impl IdentityBackend {
    fn new(version: crate::client::FileVersion) -> Self {
        let inner = MemBackend::default();
        lock(&inner.state)
            .committed
            .insert("/a".into(), b"same bytes".to_vec());
        Self {
            inner,
            version: Mutex::new(version),
            after_fetch: Mutex::new(None),
            after_child_stat: Mutex::new(None),
        }
    }
}
impl Backend for IdentityBackend {
    fn stat(&self, path: &str) -> Res<Option<PathStat>> {
        let mut result = self.inner.stat(path)?;
        if path == "/a"
            && let Some(current) = result.as_mut().and_then(|stat| stat.current.as_mut())
        {
            current.version = *lock(&self.version);
            current.round = None;
        }
        if path == "/a/child"
            && let Some(version) = lock(&self.after_child_stat).take()
        {
            *lock(&self.version) = version;
        }
        Ok(result)
    }
    fn list_dir(&self, path: &str) -> Res<Option<DirectoryListing>> {
        let mut listing = self.inner.list_dir(path)?;
        if let Some(listing) = &mut listing {
            if path == "/a" && lock(&self.inner.state).directories.contains(path) {
                listing.version = Some(*lock(&self.version));
            }
            for entry in &mut listing.entries {
                if join(path, &entry.name) == "/a" {
                    entry.version = Some(*lock(&self.version));
                }
            }
        }
        Ok(listing)
    }
    fn fetch(&self, path: &str, out: &mut File) -> Res<u64> {
        let len = self.inner.fetch(path, out)?;
        if let Some(version) = lock(&self.after_fetch).take() {
            *lock(&self.version) = version;
        }
        Ok(len)
    }
    fn upload(&self, _: &str, _: &Path, _: &mut UploadState, _: bool) -> Res<UploadOutcome> {
        Err(libc::EROFS)
    }
    fn delete(&self, _: &str) -> Res<()> {
        Err(libc::EROFS)
    }
}

fn directory_identity_backend(version: crate::client::FileVersion) -> IdentityBackend {
    let backend = IdentityBackend::new(version);
    {
        let mut state = lock(&backend.inner.state);
        state.committed.remove("/a");
        state.directories.insert("/a".into());
        state
            .committed
            .insert("/a/child".into(), b"child content".to_vec());
    }
    backend
}

struct TargetBackend {
    inner: IdentityBackend,
    root: crate::client::FileVersion,
    current_root: Mutex<crate::client::FileVersion>,
    uploads: Mutex<Vec<UploadTarget>>,
    native_ack: bool,
}

impl TargetBackend {
    fn new(directory: bool, native_ack: bool) -> Self {
        let namespace = uuid::Uuid::new_v4();
        let version = crate::client::FileVersion::Fdb {
            namespace,
            inode: uuid::Uuid::new_v4(),
            version: 1,
        };
        let root = crate::client::FileVersion::Fdb {
            namespace,
            inode: uuid::Uuid::new_v4(),
            version: 1,
        };
        Self {
            inner: if directory {
                directory_identity_backend(version)
            } else {
                IdentityBackend::new(version)
            },
            root,
            current_root: Mutex::new(root),
            uploads: Mutex::new(Vec::new()),
            native_ack,
        }
    }
}

impl Backend for TargetBackend {
    fn root_version(&self) -> Option<crate::client::FileVersion> {
        Some(self.root)
    }
    fn stat(&self, path: &str) -> Res<Option<PathStat>> {
        if path != "/" {
            return self.inner.stat(path);
        }
        Ok(Some(PathStat {
            state: "committed".into(),
            length: 0,
            current: Some(crate::client::FileStat {
                version: *lock(&self.current_root),
                length: 0,
                generation: None,
                round: None,
                barcode: String::new(),
                sha256: String::new(),
                metadata: serde_json::json!({"kind":"directory"}),
            }),
        }))
    }
    fn list_dir(&self, path: &str) -> Res<Option<DirectoryListing>> {
        let mut listing = self.inner.list_dir(path)?;
        if path == "/"
            && let Some(listing) = &mut listing
        {
            listing.version = Some(*lock(&self.current_root));
        }
        Ok(listing)
    }
    fn fetch(&self, path: &str, out: &mut File) -> Res<u64> {
        self.inner.fetch(path, out)
    }
    fn upload(&self, _: &str, _: &Path, state: &mut UploadState, _: bool) -> Res<UploadOutcome> {
        lock(&self.uploads).push(state.target());
        if self.native_ack {
            Ok(UploadOutcome::Native { committed: true })
        } else {
            Err(libc::EBUSY)
        }
    }
    fn sync(&self) -> Res<()> {
        Ok(())
    }
    fn delete(&self, _: &str) -> Res<()> {
        Err(libc::EROFS)
    }
}

#[test]
fn managed_root_version_changes_preserve_identity_but_recreation_is_stale() {
    use crate::client::FileVersion;
    let root = std::env::temp_dir().join(format!("fdb-pinned-root-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(TargetBackend::new(true, false), root.clone()).unwrap();
    if let FileVersion::Fdb { version, .. } = &mut *lock(&fs.backend().current_root) {
        *version += 1;
    }
    assert!(fs.getattr(ROOT_INO).unwrap().is_dir);
    fs.readdir(ROOT_INO).unwrap();
    let namespace = match fs.backend().root {
        FileVersion::Fdb { namespace, .. } => namespace,
        _ => unreachable!(),
    };
    *lock(&fs.backend().current_root) = FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    assert_eq!(fs.getattr(ROOT_INO), Err(libc::ESTALE));
    assert!(matches!(fs.readdir(ROOT_INO), Err(libc::ESTALE)));
    assert_eq!(fs.lookup(ROOT_INO, "a"), Err(libc::ESTALE));
    assert_eq!(lock(&fs.inodes).identity_count(), 2);
    fs.namespace_uncertain
        .store(true, std::sync::atomic::Ordering::Release);
    assert_eq!(fs.getattr(ROOT_INO), Err(libc::ESTALE));
    assert_eq!(fs.readdir(ROOT_INO).err(), Some(libc::EIO));
    drop(fs);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn managed_create_keeps_root_and_nested_parent_identity_across_failed_retries() {
    use crate::client::{FileVersion, fdb::UploadCondition};
    for nested in [false, true] {
        let root =
            std::env::temp_dir().join(format!("fdb-original-parent-{}", uuid::Uuid::new_v4()));
        let fs = TapeFs::new(TargetBackend::new(true, false), root.clone()).unwrap();
        let parent = if nested {
            fs.lookup(ROOT_INO, "a").unwrap().ino
        } else {
            ROOT_INO
        };
        let original = if nested {
            *lock(&fs.backend().inner.version)
        } else {
            fs.backend().root
        };
        let FileVersion::Fdb {
            namespace, inode, ..
        } = original
        else {
            unreachable!()
        };
        let (attr, writer) = fs.create(parent, "new", true).unwrap();
        fs.write(writer, 0, b"original body").unwrap();
        let recreated = FileVersion::Fdb {
            namespace,
            inode: uuid::Uuid::new_v4(),
            version: 1,
        };
        if nested {
            *lock(&fs.backend().inner.version) = recreated;
        } else {
            *lock(&fs.backend().current_root) = recreated;
        }
        assert_eq!(fs.flush(writer), Err(libc::EBUSY));
        assert_eq!(fs.fsync(writer), Err(libc::EBUSY));
        let expected = UploadTarget::Fdb(UploadCondition::Create {
            namespace,
            parent: inode,
        });
        assert_eq!(*lock(&fs.backend().uploads), [expected, expected]);
        assert_eq!(fs.create(parent, "another", true).err(), Some(libc::ESTALE));
        assert_eq!(fs.read(writer, 0, 100).unwrap(), b"original body");
        assert!(
            fs.cached(attr.ino)
                .unwrap()
                .unconfirmed
                .load(std::sync::atomic::Ordering::Acquire)
        );
        fs.release(writer);
        drop(fs);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn managed_overwrite_retries_keep_the_opened_revision_even_after_reopen() {
    use crate::client::{FileVersion, fdb::UploadCondition};
    let root = std::env::temp_dir().join(format!("fdb-original-file-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(TargetBackend::new(false, false), root.clone()).unwrap();
    let original = *lock(&fs.backend().inner.version);
    let attr = fs.lookup(ROOT_INO, "a").unwrap();
    let writer = fs.open(attr.ino, libc::O_WRONLY | libc::O_TRUNC).unwrap();
    fs.write(writer, 0, b"new body").unwrap();
    if let FileVersion::Fdb { version, .. } = &mut *lock(&fs.backend().inner.version) {
        *version += 1;
    }
    assert_eq!(fs.flush(writer), Err(libc::EBUSY));
    fs.release(writer);
    let writer = fs.open(attr.ino, libc::O_WRONLY).unwrap();
    assert_eq!(fs.fsync(writer), Err(libc::EBUSY));
    let expected = UploadTarget::Fdb(UploadCondition::Replace(original));
    assert_eq!(*lock(&fs.backend().uploads), [expected, expected]);
    fs.release(writer);
    drop(fs);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn managed_write_cannot_be_confirmed_by_native_ack_or_matching_path_hash() {
    let root = std::env::temp_dir().join(format!("fdb-no-native-ack-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(TargetBackend::new(false, true), root.clone()).unwrap();
    let attr = fs.lookup(ROOT_INO, "a").unwrap();
    let writer = fs.open(attr.ino, libc::O_WRONLY | libc::O_TRUNC).unwrap();
    fs.write(writer, 0, b"same bytes").unwrap();
    assert_eq!(fs.flush(writer), Err(libc::EIO));
    fs.release(writer);
    let reader = fs.open(attr.ino, libc::O_RDONLY).unwrap();
    assert_eq!(fs.read(reader, 0, 100).unwrap(), b"same bytes");
    assert!(
        fs.cached(attr.ino)
            .unwrap()
            .unconfirmed
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert_eq!(fs.sync_root(), Err(libc::EIO));
    fs.release(reader);
    drop(fs);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn managed_truncate_rejects_a_changed_revision_before_touching_cached_bytes() {
    let original = crate::client::FileVersion::Fdb {
        namespace: uuid::Uuid::new_v4(),
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-truncate-target-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(IdentityBackend::new(original), root.clone()).unwrap();
    let attr = fs.lookup(ROOT_INO, "a").unwrap();
    let reader = fs.open(attr.ino, libc::O_RDONLY).unwrap();
    if let crate::client::FileVersion::Fdb { version, .. } = &mut *lock(&fs.backend().version) {
        *version += 1;
    }
    let result = fs.open(attr.ino, libc::O_WRONLY | libc::O_TRUNC);
    assert_eq!(result, Err(libc::ESTALE));
    assert_eq!(fs.read(reader, 0, 100).unwrap(), b"same bytes");
    fs.release(reader);
    drop(fs);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn managed_lookup_rejects_a_recreated_parent_before_child_stat() {
    let namespace = uuid::Uuid::new_v4();
    let original = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-lookup-parent-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(directory_identity_backend(original), root.clone()).unwrap();
    let old = fs.lookup(ROOT_INO, "a").unwrap();
    *lock(&fs.backend().version) = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let stale = fs.lookup(old.ino, "child");
    let current = fs.lookup(ROOT_INO, "a").unwrap();
    assert_ne!(old.ino, current.ino);
    assert!(fs.lookup(current.ino, "child").is_ok());
    drop(fs);
    std::fs::remove_dir(root).unwrap();
    assert!(matches!(stale, Err(libc::ESTALE)));
}

#[test]
fn managed_lookup_rejects_a_parent_recreated_during_child_stat() {
    let namespace = uuid::Uuid::new_v4();
    let original = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-lookup-race-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(directory_identity_backend(original), root.clone()).unwrap();
    let old = fs.lookup(ROOT_INO, "a").unwrap();
    *lock(&fs.backend().after_child_stat) = Some(crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    });
    let stale = fs.lookup(old.ino, "child");
    let current = fs.lookup(ROOT_INO, "a").unwrap();
    assert_ne!(old.ino, current.ino);
    assert!(fs.lookup(current.ino, "child").is_ok());
    drop(fs);
    std::fs::remove_dir(root).unwrap();
    assert!(matches!(stale, Err(libc::ESTALE)));
}

#[test]
fn managed_lookup_keeps_a_parent_when_only_its_version_changes() {
    let namespace = uuid::Uuid::new_v4();
    let inode = uuid::Uuid::new_v4();
    let original = crate::client::FileVersion::Fdb {
        namespace,
        inode,
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-lookup-revision-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(directory_identity_backend(original), root.clone()).unwrap();
    let old = fs.lookup(ROOT_INO, "a").unwrap();
    *lock(&fs.backend().after_child_stat) = Some(crate::client::FileVersion::Fdb {
        namespace,
        inode,
        version: 2,
    });
    assert!(fs.lookup(old.ino, "child").is_ok());
    assert_eq!(fs.lookup(ROOT_INO, "a").unwrap().ino, old.ino);
    drop(fs);
    std::fs::remove_dir(root).unwrap();
}

fn changed_fdb_identities(
    namespace: uuid::Uuid,
    inode: uuid::Uuid,
) -> Vec<crate::client::FileVersion> {
    use crate::client::FileVersion;
    vec![
        FileVersion::Fdb {
            namespace: uuid::Uuid::new_v4(),
            inode,
            version: 1,
        },
        FileVersion::Fdb {
            namespace,
            inode: uuid::Uuid::new_v4(),
            version: 1,
        },
        FileVersion::Fdb {
            namespace,
            inode,
            version: 2,
        },
        FileVersion::Raft {
            round: 1,
            sequence: 1,
        },
    ]
}
#[test]
fn logical_directories_do_not_advertise_unknown_or_forged_physical_xattrs() {
    struct LogicalDirectory(IdentityBackend);
    impl Backend for LogicalDirectory {
        fn stat(&self, path: &str) -> Res<Option<PathStat>> {
            let mut result = self.0.stat(path)?;
            if let Some(stat) = &mut result {
                stat.length = 0;
                let current = stat.current.as_mut().unwrap();
                current.length = 0;
                current.generation = None;
                current.barcode.clear();
                current.sha256.clear();
                current.metadata = serde_json::json!({"kind":"directory", "xattrs":[
                    {"key":"tape.sha256", "value":"forged", "base64":false},
                    {"key":"tape.generation", "value":"999", "base64":false},
                    {"key":"tape.barcode", "value":"forged", "base64":false},
                    {"key":"user.note", "value":"真实属性", "base64":false}
                ]});
            }
            Ok(result)
        }
        fn list_dir(&self, path: &str) -> Res<Option<DirectoryListing>> {
            let mut items = self.0.list_dir(path)?;
            if let Some(items) = &mut items {
                for item in &mut items.entries {
                    item.is_dir = true;
                }
            }
            Ok(items)
        }
        fn fetch(&self, _: &str, _: &mut File) -> Res<u64> {
            Err(libc::EISDIR)
        }
        fn upload(&self, _: &str, _: &Path, _: &mut UploadState, _: bool) -> Res<UploadOutcome> {
            Err(libc::EROFS)
        }
        fn delete(&self, _: &str) -> Res<()> {
            Err(libc::EROFS)
        }
    }
    let identity = crate::client::FileVersion::Fdb {
        namespace: uuid::Uuid::new_v4(),
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("tape-logical-xattrs-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(
        LogicalDirectory(IdentityBackend::new(identity)),
        root.clone(),
    )
    .unwrap();
    let directory = fs.lookup(ROOT_INO, "a").unwrap();
    assert!(directory.is_dir);
    let names = fs.listxattr(directory.ino).unwrap();
    let names: Vec<_> = names.split(|byte| *byte == 0).collect();
    for absent in [
        "user.tape.generation",
        "user.tape.barcode",
        "user.tape.sha256",
    ] {
        assert_eq!(fs.getxattr(directory.ino, absent), Err(libc::ENODATA));
        assert!(!names.contains(&absent.as_bytes()), "{absent}");
    }
    assert_eq!(
        fs.getxattr(directory.ino, "user.note").unwrap(),
        "真实属性".as_bytes()
    );
    assert_eq!(
        fs.getxattr(directory.ino, "user.tape.version").unwrap(),
        identity.to_string().as_bytes()
    );
    drop(fs);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn managed_file_recreated_as_a_directory_keeps_old_reader_and_type_separate() {
    let namespace = uuid::Uuid::new_v4();
    let original = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-recreated-type-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(IdentityBackend::new(original), root.clone()).unwrap();
    let old = fs.lookup(ROOT_INO, "a").unwrap();
    let handle = fs.open(old.ino, libc::O_RDONLY).unwrap();
    {
        let mut state = lock(&fs.backend().inner.state);
        state.committed.remove("/a");
        state.directories.insert("/a".into());
    }
    *lock(&fs.backend().version) = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let directory = fs.lookup(ROOT_INO, "a").unwrap();
    assert_ne!(directory.ino, old.ino);
    assert!(directory.is_dir);
    assert!(!fs.getattr(old.ino).unwrap().is_dir);
    assert_eq!(fs.read(handle, 0, 100).unwrap(), b"same bytes");
    assert_eq!(
        fs.getxattr(old.ino, "user.tape.version").unwrap(),
        original.to_string().as_bytes()
    );
    assert_eq!(fs.open(old.ino, libc::O_RDONLY), Err(libc::ESTALE));
    assert!(fs.readdir_typed(directory.ino).unwrap().is_empty());
    fs.release(handle);
    drop(fs);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn managed_directory_entries_bind_identity_before_a_file_is_opened() {
    let namespace = uuid::Uuid::new_v4();
    let original = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let replacement = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-listed-inode-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(IdentityBackend::new(original), root.clone()).unwrap();
    let old = fs
        .readdir_typed(ROOT_INO)
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == "a")
        .unwrap();
    *lock(&fs.backend().version) = replacement;
    let new = fs
        .readdir_typed(ROOT_INO)
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == "a")
        .unwrap();
    assert_ne!(
        old.ino, new.ino,
        "a directory snapshot must retain the inode of the node it listed"
    );
    assert_eq!(fs.lookup(ROOT_INO, "a").unwrap().ino, new.ino);
    drop(fs);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn managed_directory_listing_rejects_a_recreated_parent_inode() {
    let namespace = uuid::Uuid::new_v4();
    let original = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let backend = IdentityBackend::new(original);
    {
        let mut state = lock(&backend.inner.state);
        state.committed.remove("/a");
        state.directories.insert("/a".into());
    }
    let root = std::env::temp_dir().join(format!("fdb-parent-inode-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(backend, root.clone()).unwrap();
    let old = fs.lookup(ROOT_INO, "a").unwrap();
    *lock(&fs.backend().version) = crate::client::FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    assert!(matches!(fs.readdir_typed(old.ino), Err(libc::ESTALE)));
    let new = fs.lookup(ROOT_INO, "a").unwrap();
    assert_ne!(old.ino, new.ino);
    assert!(fs.readdir_typed(new.ino).unwrap().is_empty());
    drop(fs);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn managed_cached_readers_keep_their_own_version_hash_and_xattrs() {
    use crate::client::FileVersion;
    let namespace = uuid::Uuid::new_v4();
    let inode = uuid::Uuid::new_v4();
    let original = FileVersion::Fdb {
        namespace,
        inode,
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-inode-metadata-{}", uuid::Uuid::new_v4()));
    let backend = IdentityBackend::new(original);
    lock(&backend.inner.state)
        .xattrs
        .entry("/a".into())
        .or_default()
        .insert("user.note".into(), b"original".to_vec());
    let fs = TapeFs::new(backend, root.clone()).unwrap();
    let a = fs.lookup(ROOT_INO, "a").unwrap();
    let old = fs.open(a.ino, libc::O_RDONLY).unwrap();
    let version = fs.getxattr(a.ino, "user.tape.version").unwrap();
    let hash = fs.getxattr(a.ino, "user.tape.sha256").unwrap();
    {
        let mut state = lock(&fs.backend().inner.state);
        state
            .committed
            .insert("/a".into(), b"externally changed bytes".to_vec());
        state
            .xattrs
            .entry("/a".into())
            .or_default()
            .insert("user.note".into(), b"new".to_vec());
    }
    *lock(&fs.backend().version) = FileVersion::Fdb {
        namespace,
        inode,
        version: 2,
    };
    assert_eq!(fs.read(old, 0, 100).unwrap(), b"same bytes");
    assert_eq!(fs.getxattr(a.ino, "user.tape.version").unwrap(), version);
    assert_eq!(fs.getxattr(a.ino, "user.tape.sha256").unwrap(), hash);
    assert_eq!(fs.getxattr(a.ino, "user.note").unwrap(), b"original");
    assert_eq!(fs.open(a.ino, libc::O_RDONLY), Err(libc::ESTALE));
    fs.release(old);
    let current = fs.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(
        fs.read(current, 0, 100).unwrap(),
        b"externally changed bytes"
    );
    assert_eq!(fs.getxattr(a.ino, "user.note").unwrap(), b"new");
    fs.release(current);
    drop(fs);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn managed_recreated_name_gets_its_own_inode_while_original_reader_is_open() {
    use crate::client::FileVersion;
    let namespace = uuid::Uuid::new_v4();
    let original = FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let replacement = FileVersion::Fdb {
        namespace,
        inode: uuid::Uuid::new_v4(),
        version: 1,
    };
    let root = std::env::temp_dir().join(format!("fdb-recreated-inode-{}", uuid::Uuid::new_v4()));
    let fs = TapeFs::new(IdentityBackend::new(original), root.clone()).unwrap();
    let a = fs.lookup(ROOT_INO, "a").unwrap();
    let old = fs.open(a.ino, libc::O_RDONLY).unwrap();
    lock(&fs.backend().inner.state)
        .committed
        .insert("/a".into(), b"replacement bytes".to_vec());
    *lock(&fs.backend().version) = replacement;
    let b = fs.lookup(ROOT_INO, "a").unwrap();
    assert_ne!(
        a.ino, b.ino,
        "distinct FDB nodes cannot share a local inode"
    );
    let current = fs.open(b.ino, libc::O_RDONLY).unwrap();
    assert_eq!(fs.read(current, 0, 100).unwrap(), b"replacement bytes");
    assert_eq!(fs.read(old, 0, 100).unwrap(), b"same bytes");
    assert_eq!(
        fs.getxattr(a.ino, "user.tape.version").unwrap(),
        original.to_string().as_bytes()
    );
    assert_eq!(
        fs.getxattr(b.ino, "user.tape.version").unwrap(),
        replacement.to_string().as_bytes()
    );
    fs.release(current);
    fs.release(old);
    drop(fs);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn managed_cache_rejects_changed_identity_even_with_identical_sha256() {
    use crate::client::FileVersion;
    let namespace = uuid::Uuid::new_v4();
    let inode = uuid::Uuid::new_v4();
    let original = FileVersion::Fdb {
        namespace,
        inode,
        version: 1,
    };
    for changed in changed_fdb_identities(namespace, inode) {
        let root = std::env::temp_dir().join(format!("tape-fdb-cache-{}", uuid::Uuid::new_v4()));
        let fs = TapeFs::new(IdentityBackend::new(original), root.clone()).unwrap();
        let a = fs.lookup(ROOT_INO, "a").unwrap();
        let old = fs.open(a.ino, libc::O_RDONLY).unwrap();
        // Ordinary content hashing cannot distinguish these identities.
        *lock(&fs.backend().version) = changed;
        assert_eq!(
            fs.open(a.ino, libc::O_RDONLY),
            Err(libc::ESTALE),
            "{changed}"
        );
        assert_eq!(fs.read(old, 0, 100).unwrap(), b"same bytes");
        fs.release(old);
        let latest = fs.lookup(ROOT_INO, "a").unwrap();
        let current = fs.open(latest.ino, libc::O_RDONLY).unwrap();
        assert_eq!(fs.read(current, 0, 100).unwrap(), b"same bytes");
        assert_eq!(
            fs.getxattr(latest.ino, "user.tape.version").unwrap(),
            changed.to_string().as_bytes()
        );
        fs.release(current);
        drop(fs);
        std::fs::remove_dir(root).unwrap();
    }
}
#[test]
fn managed_download_rejects_changed_identity_even_with_identical_sha256() {
    use crate::client::FileVersion;
    let namespace = uuid::Uuid::new_v4();
    let inode = uuid::Uuid::new_v4();
    let original = FileVersion::Fdb {
        namespace,
        inode,
        version: 1,
    };
    for changed in changed_fdb_identities(namespace, inode) {
        let root = std::env::temp_dir().join(format!("tape-fdb-download-{}", uuid::Uuid::new_v4()));
        let backend = IdentityBackend::new(original);
        *lock(&backend.after_fetch) = Some(changed);
        let fs = TapeFs::new(backend, root.clone()).unwrap();
        let a = fs.lookup(ROOT_INO, "a").unwrap();
        assert_eq!(
            fs.open(a.ino, libc::O_RDONLY),
            Err(libc::EAGAIN),
            "{changed}"
        );
        assert_eq!(std::fs::read_dir(&fs.cache_dir).unwrap().count(), 0);
        let latest = fs.lookup(ROOT_INO, "a").unwrap();
        let current = fs.open(latest.ino, libc::O_RDONLY).unwrap();
        assert_eq!(fs.read(current, 0, 100).unwrap(), b"same bytes");
        fs.release(current);
        drop(fs);
        std::fs::remove_dir(root).unwrap();
    }
}
#[test]
fn remote_replace_rejects_mixing_live_cache_then_refreshes_after_close() {
    let t = fs("remote-change");
    lock(&t.backend().state)
        .committed
        .insert("/a".into(), b"old".to_vec());
    let a = t.lookup(ROOT_INO, "a").unwrap();
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    lock(&t.backend().state)
        .committed
        .insert("/a".into(), b"external".to_vec());
    assert_eq!(t.open(a.ino, libc::O_RDONLY), Err(libc::ESTALE));
    assert_eq!(t.read(r, 0, 100).unwrap(), b"old");
    t.release(r);
    let a = t.lookup(ROOT_INO, "a").unwrap();
    assert_eq!(a.size, 8);
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"external");
    t.release(r);
}

#[test]
fn superseded_staging_does_not_pin_stale_cache_forever() {
    let t = fs("superseded-stage");
    let w = write_file(&t, ROOT_INO, "a", b"local");
    t.flush(w).unwrap();
    let ino = match &*lock(&t.handle(w).unwrap()) {
        Handle::Write { data, .. } => data.ino,
        _ => unreachable!(),
    };
    let cache = t.cached(ino).unwrap().cache.clone();
    let directory = t.cache_dir.clone();
    t.release(w);
    t.backend().commit_all();
    lock(&t.backend().state)
        .committed
        .insert("/a".into(), b"remote".to_vec());
    let a = t.lookup(ROOT_INO, "a").unwrap();
    assert_eq!(t.open(a.ino, libc::O_RDONLY), Err(libc::ESTALE));
    assert!(lock(&t.pending).is_empty());
    let a = t.lookup(ROOT_INO, "a").unwrap();
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"remote");
    t.release(r);
    drop(t);
    // The old view no longer pins memory, but its unconfirmed bytes remain.
    assert_eq!(std::fs::read(&cache).unwrap(), b"local");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn local_resize_can_reopen_without_another_lookup() {
    let t = fs("local-reopen");
    lock(&t.backend().state)
        .committed
        .insert("/a".into(), b"old".to_vec());
    let a = t.lookup(ROOT_INO, "a").unwrap();
    let w = t.open(a.ino, libc::O_WRONLY | libc::O_TRUNC).unwrap();
    t.write(w, 0, b"longer").unwrap();
    t.fsync(w).unwrap();
    t.release(w);
    let r = t.open(a.ino, libc::O_RDONLY).unwrap();
    assert_eq!(t.read(r, 0, 100).unwrap(), b"longer");
    t.release(r);
}

#[test]
fn open_refreshes_size_changed_since_last_attributes() {
    for replacement in [b"longer".as_slice(), b"x".as_slice()] {
        let t = fs("lookup-open-size");
        lock(&t.backend().state)
            .committed
            .insert("/a".into(), b"old".to_vec());
        let a = t.lookup(ROOT_INO, "a").unwrap();
        lock(&t.backend().state)
            .committed
            .insert("/a".into(), replacement.to_vec());
        let r = t.open(a.ino, libc::O_RDONLY).unwrap();
        assert_eq!(t.getattr(a.ino).unwrap().size, replacement.len() as u64);
        assert_eq!(t.read(r, 0, 100).unwrap(), replacement);
        t.release(r);
    }
}

#[test]
fn download_rejects_content_changed_between_stat_and_fetch() {
    struct ChangedOnFetch(MemBackend);
    impl Backend for ChangedOnFetch {
        fn stat(&self, p: &str) -> Res<Option<PathStat>> {
            self.0.stat(p)
        }
        fn list_dir(&self, p: &str) -> Res<Option<DirectoryListing>> {
            self.0.list_dir(p)
        }
        fn fetch(&self, p: &str, f: &mut File) -> Res<u64> {
            lock(&self.0.state)
                .committed
                .insert(p.into(), b"new".to_vec());
            self.0.fetch(p, f)
        }
        fn upload(&self, p: &str, f: &Path, c: &mut UploadState, w: bool) -> Res<UploadOutcome> {
            self.0.upload(p, f, c, w)
        }
        fn delete(&self, p: &str) -> Res<()> {
            self.0.delete(p)
        }
    }
    let backend = MemBackend::default();
    lock(&backend.state)
        .committed
        .insert("/a".into(), b"old".to_vec());
    let root = std::env::temp_dir().join(format!("tape-download-race-{}", uuid::Uuid::new_v4()));
    let t = TapeFs::new(ChangedOnFetch(backend), root.clone()).unwrap();
    let a = t.lookup(ROOT_INO, "a").unwrap();
    assert_eq!(t.open(a.ino, libc::O_RDONLY), Err(libc::EAGAIN));
    assert_eq!(std::fs::read_dir(&t.cache_dir).unwrap().count(), 0);
    drop(t);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn index_metadata_reaches_attributes_and_binary_xattrs() {
    struct MetadataBackend(MemBackend);
    impl Backend for MetadataBackend {
        fn stat(&self, p: &str) -> Res<Option<PathStat>> {
            let mut st = self.0.stat(p)?;
            if let Some(c) = st.as_mut().and_then(|s| s.current.as_mut()) {
                c.version = crate::client::FileVersion::Raft {
                    round: 7,
                    sequence: 12,
                };
                c.metadata = serde_json::json!({"modify_time": "2026-09-24T01:02:03.123456789Z", "xattrs": [
                    {"key": "note", "value": "中文", "base64": false},
                    {"key": "user.binary", "value": "AAEC /w==", "base64": true},
                    {"key": "bad", "value": "!", "base64": true},
                    {"key": "tape.version", "value": "伪造", "base64": false}
                ]});
            }
            Ok(st)
        }
        fn list_dir(&self, p: &str) -> Res<Option<DirectoryListing>> {
            self.0.list_dir(p)
        }
        fn fetch(&self, p: &str, f: &mut File) -> Res<u64> {
            self.0.fetch(p, f)
        }
        fn upload(&self, p: &str, f: &Path, c: &mut UploadState, w: bool) -> Res<UploadOutcome> {
            self.0.upload(p, f, c, w)
        }
        fn delete(&self, p: &str) -> Res<()> {
            self.0.delete(p)
        }
    }
    let backend = MemBackend::default();
    lock(&backend.state)
        .committed
        .insert("/a".into(), b"data".to_vec());
    let root = std::env::temp_dir().join(format!("tape-meta-{}", uuid::Uuid::new_v4()));
    let t = TapeFs::new(MetadataBackend(backend), root.clone()).unwrap();
    let a = t.lookup(ROOT_INO, "a").unwrap();
    let expected = chrono::DateTime::parse_from_rfc3339("2026-09-24T01:02:03.123456789Z").unwrap();
    assert_eq!(a.mtime, SystemTime::from(expected));
    assert_eq!(t.getxattr(a.ino, "user.tape.version").unwrap(), b"7.12");
    assert_eq!(t.getxattr(a.ino, "user.note").unwrap(), "中文".as_bytes());
    assert_eq!(t.getxattr(a.ino, "user.binary").unwrap(), [0, 1, 2, 255]);
    assert_eq!(t.getxattr(a.ino, "user.bad"), Err(libc::EIO));
    let names = t.listxattr(a.ino).unwrap();
    assert!(names.split(|b| *b == 0).any(|n| n == b"user.binary"));
    assert_eq!(
        names
            .split(|b| *b == 0)
            .filter(|n| *n == b"user.tape.version")
            .count(),
        1
    );
    drop(t);
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn errno_mapping() {
    let r = |status: u16, body: &str| {
        errno_of(&ClientError::Rejected {
            status,
            body: body.into(),
        })
    };
    assert_eq!(r(409, "path_busy"), libc::EBUSY);
    assert_eq!(r(409, r#"{"error":"is_directory"}"#), libc::EISDIR);
    assert_eq!(r(409, r#"{"error":"not_directory"}"#), libc::ENOTDIR);
    assert_eq!(r(409, r#"{"error":"not_empty"}"#), libc::ENOTEMPTY);
    assert_eq!(
        r(409, r#"{"error":"path_busy","path":"/is_directory"}"#),
        libc::EBUSY
    );
    assert_eq!(r(412, "exists"), libc::EEXIST);
    assert_eq!(r(503, "read_only"), libc::EROFS);
    assert_eq!(r(503, "not_serving"), libc::EBUSY);
    assert_eq!(r(507, "too_large"), libc::EFBIG);
    assert_eq!(r(507, "no_tape"), libc::ENOSPC);
    assert_eq!(
        errno_of(&ClientError::NoLeader(String::new())),
        libc::EBUSY,
        "恢复中不是不存在"
    );
    assert_eq!(
        errno_of(&ClientError::Indeterminate(String::new())),
        libc::EIO
    );
}

#[test]
fn cache_directory_is_private_and_preserves_existing_files() {
    let dir = std::env::temp_dir().join(format!("tapefs-cache-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let sentinel = dir.join("keep");
    std::fs::write(&sentinel, b"existing").unwrap();
    let a = TapeFs::new(MemBackend::default(), dir.clone()).unwrap();
    let b = TapeFs::new(MemBackend::default(), dir.clone()).unwrap();
    assert_ne!(a.cache_dir, b.cache_dir);
    let child = a.cache_dir.clone();
    drop(a);
    assert!(!child.exists());
    assert!(b.cache_dir.is_dir());
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"existing");
    drop(b);
    std::fs::remove_file(sentinel).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
