use super::*;
use nix::libc;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Mutex, atomic::Ordering};
use tape_rs::tapefs::MemBackend;
use tape_rs::tapefs::{Backend, Res, UploadOutcome, UploadState};

#[test]
fn fdb_mount_requires_an_explicit_library_pool_and_namespace() {
    let namespace = uuid::Uuid::new_v4().to_string();
    let pool = uuid::Uuid::new_v4().to_string();
    let arguments = vec![
        "tape-fuse",
        "-e",
        "127.0.0.1:7401",
        "--fdb-namespace",
        &namespace,
        "--library",
        "SIM",
        "--pool",
        &pool,
        "--cache-dir",
        "/tmp/cache",
        "/tmp/mount",
    ];
    let parsed = Args::try_parse_from(&arguments).unwrap();
    assert_eq!(
        parsed.fdb_namespace,
        Some(uuid::Uuid::parse_str(&namespace).unwrap())
    );
    assert_eq!(parsed.pool.as_deref(), Some(pool.as_str()));
    assert!(parsed.fdb_journal_dir.is_none());
    let mut writable = arguments.clone();
    writable.extend(["--fdb-journal-dir", "/tmp/fdb-journals"]);
    let parsed = Args::try_parse_from(&writable).unwrap();
    assert_eq!(
        parsed.fdb_journal_dir,
        Some(PathBuf::from("/tmp/fdb-journals"))
    );
    let index = writable
        .iter()
        .position(|argument| *argument == "--fdb-namespace")
        .unwrap();
    writable.drain(index..index + 2);
    assert!(Args::try_parse_from(writable).is_err());
    for flag in ["--library", "--pool", "--fdb-namespace"] {
        let mut missing = arguments.clone();
        let index = missing
            .iter()
            .position(|argument| *argument == flag)
            .unwrap();
        missing.drain(index..index + 2);
        assert!(Args::try_parse_from(missing).is_err());
    }
    let mut local = arguments;
    local.extend(["--library-changer", "/dev/sg0"]);
    assert!(Args::try_parse_from(local).is_err());
}

#[test]
fn replicated_mount_selects_only_the_parent_pool_and_accepts_a_journal() {
    let pool = uuid::Uuid::new_v4().to_string();
    let args = [
        "tape-fuse",
        "-e",
        "127.0.0.1:7401",
        "--replicated-pool",
        &pool,
        "--cache-dir",
        "/tmp/cache",
        "--fdb-journal-dir",
        "/tmp/originals",
        "/tmp/mount",
    ];
    let parsed = Args::try_parse_from(args).unwrap();
    assert_eq!(parsed.replicated_pool, Some(pool.parse().unwrap()));
    assert_eq!(
        parsed.fdb_journal_dir,
        Some(PathBuf::from("/tmp/originals"))
    );
    for option in [
        ["--library", "SIM"],
        ["--pool", &pool],
        ["--fdb-namespace", &pool],
        ["--logical-library", &pool],
        ["--library-changer", "/dev/sg0"],
    ] {
        assert!(
            Args::try_parse_from(args.into_iter().chain(option)).is_err(),
            "{option:?}"
        );
    }
}

mod library_support {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../tests/support/library_fixture.rs"
    ));
}

#[test]
#[ignore = "需要 /dev/fuse 和内核挂载权限；介质仅为 SimTransport"]
fn kernel_multi_volume_library() {
    let fixture = library_support::Fixture::new();
    let shared = std::sync::Arc::new(Mutex::new(fixture.formatted()));
    let root = fixture.path.with_extension("fuse");
    let mount = root.join("mount");
    let cache = root.join("cache");
    std::fs::create_dir_all(&mount).unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    let fs = TapeFs::new(tape_rs::library::LibraryBackend(shared.clone()), cache).unwrap();
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("tape-library-test".into()),
        MountOption::DefaultPermissions,
    ];
    let session = fuser::spawn_mount(Adapter::new(fs), &mount, &config).unwrap();
    for barcode in ["LIB001L8", "LIB002L8"] {
        let dir = mount.join("pool").join(barcode).join("kernel");
        std::fs::create_dir(&dir).unwrap();
        let mut f = std::fs::File::create(dir.join("file")).unwrap();
        f.write_all(barcode.as_bytes()).unwrap();
        f.sync_all().unwrap();
        drop(f);
        std::os::unix::fs::symlink("file", dir.join("link")).unwrap();
        assert_eq!(std::fs::read(dir.join("link")).unwrap(), barcode.as_bytes());
    }
    for barcode in ["LIB001L8", "LIB002L8", "LIB001L8"] {
        let dir = mount.join("pool").join(barcode).join("kernel");
        assert_eq!(std::fs::read(dir.join("file")).unwrap(), barcode.as_bytes());
        std::fs::rename(dir.join("file"), dir.join("renamed")).unwrap();
        std::fs::rename(dir.join("renamed"), dir.join("file")).unwrap();
    }
    let cross = std::fs::rename(
        mount.join("pool/LIB001L8/kernel/file"),
        mount.join("pool/LIB002L8/kernel/other"),
    );
    assert_eq!(cross.unwrap_err().raw_os_error(), Some(libc::EXDEV));
    session.umount_and_join().unwrap();
    shared.lock().unwrap().close().unwrap();
    assert!(fixture.sim.loaded_barcode(0).is_none());
    std::fs::remove_dir_all(root).unwrap();
}

struct SharedMem {
    inner: std::sync::Arc<MemBackend>,
    reject_upload: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Backend for SharedMem {
    fn change_xattr(&self, p: &str, n: &str, v: Option<&[u8]>, flags: u32) -> Res<()> {
        self.inner.change_xattr(p, n, v, flags)
    }

    fn mkdir(&self, p: &str) -> Res<()> {
        self.inner.mkdir(p)
    }
    fn rename(&self, from: &str, to: &str, no_replace: bool) -> Res<()> {
        // 故障探针模拟跨卷 EXDEV，随后拒绝 mv 回退的目标上传。
        if self.reject_upload.load(Ordering::Relaxed) {
            return Err(libc::EXDEV);
        }
        self.inner.rename(from, to, no_replace)
    }
    fn rmdir(&self, p: &str) -> Res<()> {
        self.inner.rmdir(p)
    }
    fn stat(&self, p: &str) -> Res<Option<tape_rs::client::PathStat>> {
        self.inner.stat(p)
    }
    fn list_dir(&self, p: &str) -> Res<Option<tape_rs::tapefs::DirectoryListing>> {
        self.inner.list_dir(p)
    }
    fn fetch(&self, p: &str, f: &mut std::fs::File) -> Res<u64> {
        self.inner.fetch(p, f)
    }
    fn upload(&self, p: &str, f: &Path, c: &mut UploadState, w: bool) -> Res<UploadOutcome> {
        if self.reject_upload.load(Ordering::Relaxed) {
            return Err(libc::ENOSPC);
        }
        self.inner.upload(p, f, c, w)
    }
    fn delete(&self, p: &str) -> Res<()> {
        self.inner.delete(p)
    }
}

/// 需要 FUSE 挂载权限、GNU mv 和 Python 3；仅内存后端。
#[test]
#[ignore = "需要本机 FUSE、mv 和 python3"]
fn kernel_mv_and_mmap() {
    let root = std::env::temp_dir().join(format!("tape-fuse-tools-{}", uuid::Uuid::new_v4()));
    let mount = root.join("mnt");
    std::fs::create_dir_all(&mount).unwrap();
    let backend = std::sync::Arc::new(MemBackend::default());
    let reject_upload = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fs = TapeFs::new(
        SharedMem {
            inner: backend.clone(),
            reject_upload: reject_upload.clone(),
        },
        root.join("cache"),
    )
    .unwrap();
    let mut config = Config::default();
    config.n_threads = Some(4);
    config.mount_options = vec![
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    let session = fuser::spawn_mount(Adapter::new(fs), &mount, &config).unwrap();
    let path = mount.join("source");
    let mut w = std::fs::File::create(&path).unwrap();
    w.write_all(b"mapped content").unwrap();
    w.sync_all().unwrap();
    drop(w);
    let mmap = std::process::Command::new("python3").args(["-c", "import mmap,sys; f=open(sys.argv[1],'rb'); m=mmap.mmap(f.fileno(),0,access=mmap.ACCESS_READ); assert m[:]==b'mapped content'; m.close(); f.close(); f=open(sys.argv[1],'r+b'); assert f.read()==b'mapped content'; f.close()"]).arg(&path).output().unwrap();
    let dest = mount.join("destination");
    let moved = std::process::Command::new("mv")
        .arg(&path)
        .arg(&dest)
        .output()
        .unwrap();
    // close 仅暂存：模拟后台提交后再核对可读内容。
    backend.commit_all();
    let source_exists = path.exists();
    let data = std::fs::read(&dest);
    // 跨卷 EXDEV 回退且目标暂存失败时，mv 必须保留已提交源文件。
    reject_upload.store(true, Ordering::Relaxed);
    let failed_move = std::process::Command::new("mv")
        .arg(&dest)
        .arg(mount.join("rejected"))
        .output()
        .unwrap();
    let retained = std::fs::read(&dest);
    session.umount_and_join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        !failed_move.status.success(),
        "目标暂存失败不能报告移动成功"
    );
    assert_eq!(retained.unwrap(), b"mapped content");
    assert!(
        mmap.status.success(),
        "mmap: {}; mv status {:?}: {}",
        String::from_utf8_lossy(&mmap.stderr),
        moved.status,
        String::from_utf8_lossy(&moved.stderr)
    );
    assert!(
        moved.status.success(),
        "mv: {}",
        String::from_utf8_lossy(&moved.stderr)
    );
    assert!(!source_exists);
    assert_eq!(data.unwrap(), b"mapped content");
}

/// 在 LOOKUP 返回旧属性后替换远端内容，覆盖实际内核的 ESTALE 重试路径。
#[test]
#[ignore = "需要本机 FUSE 挂载权限"]
fn kernel_remote_resize_between_lookup_and_open() {
    struct ReplaceAfterStat {
        inner: MemBackend,
        replacements: std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
    }
    impl Backend for ReplaceAfterStat {
        fn stat(&self, p: &str) -> Res<Option<tape_rs::client::PathStat>> {
            let old = self.inner.stat(p)?;
            if let Some(data) = self.replacements.lock().unwrap().remove(p) {
                self.inner
                    .state
                    .lock()
                    .unwrap()
                    .committed
                    .insert(p.into(), data);
            }
            Ok(old)
        }
        fn list_dir(&self, p: &str) -> Res<Option<tape_rs::tapefs::DirectoryListing>> {
            self.inner.list_dir(p)
        }
        fn fetch(&self, p: &str, f: &mut std::fs::File) -> Res<u64> {
            self.inner.fetch(p, f)
        }
        fn upload(&self, p: &str, f: &Path, c: &mut UploadState, w: bool) -> Res<UploadOutcome> {
            self.inner.upload(p, f, c, w)
        }
        fn delete(&self, p: &str) -> Res<()> {
            self.inner.delete(p)
        }
    }
    let root = std::env::temp_dir().join(format!("tape-fuse-resize-{}", uuid::Uuid::new_v4()));
    let mount = root.join("mnt");
    std::fs::create_dir_all(&mount).unwrap();
    let inner = MemBackend::default();
    let replacements = std::collections::BTreeMap::from([
        ("/grow".to_string(), vec![b'G'; 16384]),
        ("/shrink".to_string(), vec![b'S'; 1024]),
    ]);
    for path in replacements.keys() {
        inner
            .state
            .lock()
            .unwrap()
            .committed
            .insert(path.clone(), vec![b'O'; 8192]);
    }
    let backend = ReplaceAfterStat {
        inner,
        replacements: std::sync::Mutex::new(replacements.clone()),
    };
    let fs = TapeFs::new(backend, root.join("cache")).unwrap();
    let mut config = Config::default();
    config.n_threads = Some(4);
    let session = fuser::spawn_mount(Adapter::new(fs), &mount, &config).unwrap();
    let results: Vec<_> = replacements
        .iter()
        .map(|(name, expected)| {
            let path = mount.join(name.trim_start_matches('/'));
            // Linux 可以自行重新 LOOKUP；若把 ESTALE 返回应用，则显式刷新后重试。
            // 不主动查询属性，避免读取辅助函数掩盖 OPEN 后的旧长度。
            let read = || -> std::io::Result<Vec<u8>> {
                let mut file = std::fs::File::open(&path)?;
                let mut out = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        return Ok(out);
                    }
                    out.extend_from_slice(&buf[..n]);
                }
            };
            let first = read();
            let result = match first {
                Err(e) if e.raw_os_error() == Some(libc::ESTALE) => {
                    std::fs::metadata(&path).and_then(|_| read())
                }
                other => other,
            };
            (name.clone(), result, expected.clone())
        })
        .collect();
    session.umount_and_join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    for (name, result, expected) in results {
        assert_eq!(result.unwrap(), expected, "{name}: 不得按旧长度截断或补零");
    }
}

/// 外部替换不能混入仍存活的映射，全部释放后可以重新下载。
#[test]
#[ignore = "需要本机 FUSE 和 python3"]
fn kernel_remote_replace_preserves_mapping_until_release() {
    use std::io::BufRead;
    use std::process::Stdio;
    let root = std::env::temp_dir().join(format!("tape-fuse-remote-{}", uuid::Uuid::new_v4()));
    let mount = root.join("mnt");
    std::fs::create_dir_all(&mount).unwrap();
    let inner = std::sync::Arc::new(MemBackend::default());
    inner
        .state
        .lock()
        .unwrap()
        .committed
        .insert("/file".into(), vec![b'A'; 8192]);
    let backend = SharedMem {
        inner: inner.clone(),
        reject_upload: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let fs = TapeFs::new(backend, root.join("cache")).unwrap();
    let mut config = Config::default();
    config.n_threads = Some(4);
    let session = fuser::spawn_mount(Adapter::new(fs), &mount, &config).unwrap();
    let mut child = std::process::Command::new("python3")
        .args([
            "-c",
            r#"
import errno,mmap,os,sys,time
p=sys.argv[1]+'/file'
r=os.open(p,os.O_RDONLY)
m=mmap.mmap(r,0,flags=mmap.MAP_SHARED,prot=mmap.PROT_READ)
assert m[:4096]==b'A'*4096
print('ready',flush=True)
assert sys.stdin.readline().strip()=='replace'
try:
    unexpected=os.open(p,os.O_RDONLY)
except OSError as e:
    assert e.errno==errno.ESTALE,e
else:
    os.close(unexpected)
    raise AssertionError('live old mapping must reject remote replacement')
# 映射中尚未显式读取的部分也必须保持旧内容。
assert m[:]==b'A'*8192
os.close(r)
assert m[:]==b'A'*8192
m.close()
for attempt in range(100):
    try:
        with open(p,'rb') as f:
            assert f.read()==b'B'*16384
        break
    except OSError as e:
        if e.errno!=errno.ESTALE or attempt==99: raise
        time.sleep(0.01)
"#,
        ])
        .arg(&mount)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    if ready.trim() == "ready" {
        inner
            .state
            .lock()
            .unwrap()
            .committed
            .insert("/file".into(), vec![b'B'; 16384]);
        child.stdin.take().unwrap().write_all(b"replace\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    session.umount_and_join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(ready.trim(), "ready");
}

/// 页缓存下同 inode 的可见性；仅内存后端，不接触磁带。
#[test]
#[ignore = "需要本机 FUSE 和 python3"]
fn kernel_cached_visibility() {
    let root = std::env::temp_dir().join(format!("tape-fuse-cache-{}", uuid::Uuid::new_v4()));
    let mount = root.join("mnt");
    std::fs::create_dir_all(&mount).unwrap();
    let fs = TapeFs::new(MemBackend::default(), root.join("cache")).unwrap();
    let mut config = Config::default();
    config.n_threads = Some(4);
    let session = fuser::spawn_mount(Adapter::new(fs), &mount, &config).unwrap();
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            r#"
import os,mmap,sys
p=sys.argv[1]+'/file'
w=os.open(p,os.O_CREAT|os.O_EXCL|os.O_WRONLY,0o600)
os.write(w,b'A'*8192)
r=os.open(p,os.O_RDONLY)
assert os.pread(r,8192,0)==b'A'*8192, 'write must be visible before fsync'
m=mmap.mmap(r,0,flags=mmap.MAP_SHARED,prot=mmap.PROT_READ)
assert m[:]==b'A'*8192
os.fsync(w); os.close(w)
w=os.open(p,os.O_WRONLY|os.O_TRUNC)
assert os.fstat(r).st_size==0 and os.pread(r,8192,0)==b''
os.write(w,b'B'*4096)
assert os.pread(r,8192,0)==b'B'*4096
assert m[:4096]==b'B'*4096
os.fsync(w); os.close(w)
old_ino=os.fstat(r).st_ino
os.unlink(p)
assert os.pread(r,8192,0)==b'B'*4096
w=os.open(p,os.O_CREAT|os.O_EXCL|os.O_WRONLY,0o600)
os.write(w,b'C'*8192); os.fsync(w); os.close(w)
assert os.stat(p).st_ino!=old_ino
assert open(p,'rb').read()==b'C'*8192
assert os.fstat(r).st_size==4096
assert os.pread(r,8192,0)==b'B'*4096 and m[:4096]==b'B'*4096
os.close(r)
assert m[:4096]==b'B'*4096
m.close(); os.unlink(p)
# LE 支持 O_RDWR、多个 writer、追加、随机覆盖和任意截断。
a=os.open(p,os.O_CREAT|os.O_EXCL|os.O_RDWR,0o600)
os.write(a,b'12345')
b=os.open(p,os.O_WRONLY|os.O_APPEND)
os.write(b,b'67')
assert os.pread(a,100,0)==b'1234567'
os.pwrite(a,b'XX',1)
os.ftruncate(a,10)
assert os.pread(a,100,0)==b'1XX4567'+b'\0'*3
os.ftruncate(a,3)
os.fsync(a); os.close(a)
os.write(b,b'89')
os.fsync(b); os.close(b)
assert open(p,'rb').read()==b'1XX89'
os.unlink(p)
"#,
        ])
        .arg(&mount)
        .output()
        .unwrap();
    session.umount_and_join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 索引→catalog元数据→实际内核：不访问磁带。
#[test]
#[ignore = "需要本机 FUSE 挂载权限"]
fn kernel_existing_symlinks() {
    struct Links {
        inner: MemBackend,
        records: Mutex<Vec<tape_rs::ltfs::index_projection::VolumePathRecord>>,
    }
    impl Backend for Links {
        fn stat(&self, p: &str) -> Res<Option<tape_rs::client::PathStat>> {
            let mut s = self.inner.stat(p)?;
            let records = self.records.lock().unwrap();
            if let Some(r) = records.iter().find(|r| r.path == p)
                && let Some(c) = s.as_mut().and_then(|s| s.current.as_mut())
            {
                c.length = r.length;
                c.sha256.clear();
                c.metadata = r.metadata.clone();
            }
            Ok(s)
        }
        fn list_dir(&self, p: &str) -> Res<Option<tape_rs::tapefs::DirectoryListing>> {
            let Some(mut items) = self.inner.list_dir(p)? else {
                return Ok(None);
            };
            let records = self.records.lock().unwrap();
            for item in items.entries.iter_mut().filter(|item| !item.is_dir) {
                let path = tape_rs::tapefs::join(p, &item.name);
                if let Some(record) = records.iter().find(|record| record.path == path) {
                    item.is_symlink = Some(record.metadata["kind"] == "symlink");
                }
            }
            Ok(Some(items))
        }
        fn fetch(&self, p: &str, f: &mut std::fs::File) -> Res<u64> {
            self.inner.fetch(p, f)
        }
        fn upload(&self, _: &str, _: &Path, _: &mut UploadState, _: bool) -> Res<UploadOutcome> {
            Err(libc::EROFS)
        }
        fn symlink(&self, target: &str, p: &str) -> Res<()> {
            let mut records = self.records.lock().unwrap();
            let mut state = self.inner.state.lock().unwrap();
            if state.committed.contains_key(p) {
                return Err(libc::EEXIST);
            }
            state.committed.insert(p.into(), Vec::new());
            records.push(tape_rs::ltfs::index_projection::VolumePathRecord {
                path: p.into(),
                length: 0,
                sha256: String::new(),
                version: (1, 1),
                deleted: false,
                metadata: serde_json::json!({"kind":"symlink", "symlink":target}),
            });
            Ok(())
        }
        fn delete(&self, _: &str) -> Res<()> {
            Err(libc::EROFS)
        }
    }
    let mut index =
        tape_rs::ltfs::index::LtfsIndex::empty(uuid::Uuid::new_v4(), "test".into(), 'b');
    let inner = MemBackend::default();
    inner
        .state
        .lock()
        .unwrap()
        .committed
        .insert("/target".into(), b"target content".to_vec());
    inner
        .state
        .lock()
        .unwrap()
        .directories
        .insert("/dir".into());
    inner
        .state
        .lock()
        .unwrap()
        .committed
        .insert("/dir/child".into(), b"child".to_vec());
    for (name, target) in [
        ("link", "target"),
        ("chain", "link"),
        ("dangling", "absent"),
        ("loop", "loop"),
        ("directory", "dir"),
        ("中文", "target"),
    ] {
        index.root.files.push(tape_rs::ltfs::index::FileNode {
            name: name.into(),
            symlink: Some(target.into()),
            ..Default::default()
        });
        inner
            .state
            .lock()
            .unwrap()
            .committed
            .insert(format!("/{name}"), b"target content".to_vec());
    }
    let records = tape_rs::ltfs::index_projection::project_volume_index(&index).0;
    let root = std::env::temp_dir().join(format!("tape-symlink-{}", uuid::Uuid::new_v4()));
    let mount = root.join("mnt");
    std::fs::create_dir_all(&mount).unwrap();
    let fs = TapeFs::new(
        Links {
            inner,
            records: Mutex::new(records),
        },
        root.join("cache"),
    )
    .unwrap();
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    let session = fuser::spawn_mount(Adapter::new(fs), &mount, &config).unwrap();
    let output = std::process::Command::new("python3")
            .args([
                "-c",
                r#"
import os,sys,mmap,errno
p=sys.argv[1]
assert os.path.islink(p+'/link')
assert os.readlink(p+'/link')=='target'
assert os.lstat(p+'/link').st_size==len('target')
for n in ('link','chain','中文'):
    assert open(p+'/'+n,'rb').read()==b'target content'
assert open(p+'/directory/child','rb').read()==b'child'
assert os.readlink(p+'/dangling')=='absent'
for n,e in (('dangling',errno.ENOENT),('loop',errno.ELOOP)):
    try: open(p+'/'+n,'rb')
    except OSError as ex: assert ex.errno==e
    else: raise AssertionError(n)
with open(p+'/link','rb') as f:
    with mmap.mmap(f.fileno(),0,access=mmap.ACCESS_READ) as m: assert m[:]==b'target content'
assert next(x for x in os.scandir(p) if x.name=='link').is_symlink()
for n,target in [('created','target'),('created-dangling','absent'),('created-dir','dir'),('created-loop','created-loop'),('新链接','target')]:
    os.symlink(target,p+'/'+n)
    assert os.path.islink(p+'/'+n)
    assert os.readlink(p+'/'+n)==target
    assert os.lstat(p+'/'+n).st_size==len(target.encode())
assert open(p+'/created','rb').read()==b'target content'
assert open(p+'/created-dir/child','rb').read()==b'child'
try: os.symlink('other',p+'/created')
except FileExistsError: pass
else: raise AssertionError('duplicate link accepted')
with open(p+'/created','rb') as f:
    with mmap.mmap(f.fileno(),0,access=mmap.ACCESS_READ) as m: assert m[:]==b'target content'

"#,
            ])
            .arg(&mount)
            .output()
            .unwrap();
    session.umount_and_join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 只使用内存后端；需本机 /dev/fuse 与挂载权限，不接触磁带。
#[test]
#[ignore = "需要本机 FUSE 挂载权限"]
fn kernel_file_operations() {
    let root = std::env::temp_dir().join(format!("tape-fuse-test-{}", uuid::Uuid::new_v4()));
    let mount = root.join("mnt");
    std::fs::create_dir_all(&mount).unwrap();
    let backend = std::sync::Arc::new(MemBackend::default());
    let make_fs = || {
        TapeFs::new(
            SharedMem {
                inner: backend.clone(),
                reject_upload: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            root.join("cache"),
        )
        .unwrap()
    };
    let fs = make_fs();
    let adapter = Adapter::new(fs);
    let mut config = Config::default();
    config.n_threads = Some(4);
    config.mount_options = vec![
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    let session = fuser::spawn_mount(adapter, &mount, &config).unwrap();
    let dir = mount.join("dir");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("file");
    let mut w = std::fs::File::create(&path).unwrap();
    w.write_all(b"old data").unwrap();
    w.sync_all().unwrap();
    drop(w);
    let mut reader = std::fs::File::open(&path).unwrap();
    let mut w = std::fs::File::create(&path).unwrap();
    w.write_all(b"replacement").unwrap();
    w.sync_all().unwrap();
    drop(w);
    assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    use std::os::unix::fs::MetadataExt;
    let ino = std::fs::metadata(&path).unwrap().ino();
    let renamed = dir.join("renamed");
    let mut renamed_writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    std::fs::rename(&path, &renamed).unwrap();
    renamed_writer.write_all(b"replacement").unwrap();
    renamed_writer.sync_all().unwrap();
    drop(renamed_writer);
    assert!(!path.exists());
    assert_eq!(std::fs::metadata(&renamed).unwrap().ino(), ino);
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import os,sys,errno
p,d=sys.argv[1:]
def error(code, fn):
    try: fn()
    except OSError as e: assert e.errno == code, (e.errno, code)
    else: raise AssertionError('expected errno '+str(code))
v=b'\x00\xff<>&'+bytes(range(256))
os.setxattr(p,'user.binary',v,os.XATTR_CREATE)
assert os.getxattr(p,'user.binary')==v
error(errno.EEXIST,lambda:os.setxattr(p,'user.binary',b'x',os.XATTR_CREATE))
error(errno.ENODATA,lambda:os.setxattr(p,'user.missing',b'x',os.XATTR_REPLACE))
os.setxattr(p,'user.binary',b'\xff\x00',os.XATTR_REPLACE)
assert os.getxattr(p,'user.binary')==b'\xff\x00'
os.setxattr(p,'user.empty',b'')
os.setxattr(p,'user.large',bytes(range(256))*256)
assert len(os.getxattr(p,'user.large'))==65536
assert 'user.binary' in os.listxattr(p)
os.removexattr(p,'user.binary')
error(errno.ENODATA,lambda:os.getxattr(p,'user.binary'))
error(errno.ENODATA,lambda:os.removexattr(p,'user.binary'))
error(errno.EPERM,lambda:os.setxattr(p,'user.tape.state',b'bad'))
os.setxattr(d,'user.dir',v)
assert os.getxattr(d,'user.dir')==v
assert 'user.dir' in os.listxattr(d)
with open(p,'r+b',buffering=0) as f:
    f.write(b'new')
    os.setxattr(p,'user.dirty',v)
    f.write(b'data')
    os.fsync(f.fileno())
assert os.getxattr(p,'user.dirty')==v
print('PASS kernel binary/create/replace/remove/directory/dirty-writer/64KiB xattrs')
"#,
        )
        .arg(&renamed)
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    std::fs::remove_file(&renamed).unwrap();
    let mut old = Vec::new();
    reader.read_to_end(&mut old).unwrap();
    assert_eq!(old, b"newdatament");
    drop(reader);
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
    std::fs::remove_dir(&dir).unwrap();
    std::fs::create_dir(mount.join("empty-before-rename")).unwrap();
    std::fs::rename(
        mount.join("empty-before-rename"),
        mount.join("empty-after-remount"),
    )
    .unwrap();
    session.umount_and_join().unwrap();
    let session = fuser::spawn_mount(Adapter::new(make_fs()), &mount, &config).unwrap();
    let empty = mount.join("empty-after-remount");
    assert!(empty.is_dir());
    assert!(std::fs::read_dir(&empty).unwrap().next().is_none());
    std::fs::remove_dir(&empty).unwrap();
    session.umount_and_join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
