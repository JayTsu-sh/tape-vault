//! 挂载 inode、当前路径与目录中持久身份之间的映射。
use std::collections::{BTreeSet, HashMap};

use nix::libc;

use super::{ROOT_INO, Res};

pub(super) fn within(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('/'))
}

struct InodeRecord {
    path: String,
    fdb_identity: Option<(uuid::Uuid, uuid::Uuid)>,
}

#[derive(Default)]
pub(super) struct Inodes {
    by_ino: HashMap<u64, InodeRecord>,
    by_path: HashMap<String, u64>,
    by_fdb_identity: HashMap<(uuid::Uuid, uuid::Uuid), u64>,
    next: u64,
}

impl Inodes {
    pub(super) fn get_or_assign(&mut self, path: &str) -> u64 {
        if path == "/" {
            return ROOT_INO;
        }
        if let Some(i) = self.by_path.get(path) {
            return *i;
        }
        self.next = self.next.max(ROOT_INO) + 1;
        self.by_ino.insert(
            self.next,
            InodeRecord {
                path: path.to_string(),
                fdb_identity: None,
            },
        );
        self.by_path.insert(path.to_string(), self.next);
        self.next
    }

    pub(super) fn get_or_bind(
        &mut self,
        path: &str,
        version: Option<crate::client::FileVersion>,
    ) -> u64 {
        let Some(crate::client::FileVersion::Fdb {
            namespace, inode, ..
        }) = version
        else {
            return self.get_or_assign(path);
        };
        if path == "/" {
            self.by_ino.entry(ROOT_INO).or_insert_with(|| InodeRecord {
                path: "/".into(),
                fdb_identity: Some((namespace, inode)),
            });
            self.by_path.insert("/".into(), ROOT_INO);
            if self.by_ino[&ROOT_INO].fdb_identity == Some((namespace, inode)) {
                self.by_fdb_identity
                    .entry((namespace, inode))
                    .or_insert(ROOT_INO);
            }
            return ROOT_INO;
        }
        let identity = (namespace, inode);
        if let Some(&ino) = self.by_fdb_identity.get(&identity) {
            let record = self
                .by_ino
                .get_mut(&ino)
                .expect("FDB identity has a local inode");
            if record.path != path {
                if self.by_path.get(&record.path) == Some(&ino) {
                    self.by_path.remove(&record.path);
                }
                record.path = path.to_owned();
            }
            self.by_path.insert(path.to_owned(), ino);
            return ino;
        }
        let existing = self.get_or_assign(path);
        let ino = if self.by_ino[&existing].fdb_identity.is_some() {
            self.by_path.remove(path);
            self.get_or_assign(path)
        } else {
            existing
        };
        self.by_ino
            .get_mut(&ino)
            .expect("allocated local inode")
            .fdb_identity = Some(identity);
        self.by_fdb_identity.insert(identity, ino);
        ino
    }

    pub(super) fn path(&self, ino: u64) -> Option<String> {
        if ino == ROOT_INO {
            return Some("/".to_string());
        }
        self.by_ino.get(&ino).map(|record| record.path.clone())
    }

    pub(super) fn bind_upload(
        &mut self,
        ino: u64,
        namespace: uuid::Uuid,
        inode: uuid::Uuid,
    ) -> Res<()> {
        if self
            .by_fdb_identity
            .get(&(namespace, inode))
            .is_some_and(|existing| *existing != ino)
        {
            return Err(libc::ESTALE);
        }
        let record = self.by_ino.get_mut(&ino).ok_or(libc::ESTALE)?;
        if record
            .fdb_identity
            .is_some_and(|id| id != (namespace, inode))
        {
            return Err(libc::ESTALE);
        }
        record.fdb_identity = Some((namespace, inode));
        self.by_fdb_identity.insert((namespace, inode), ino);
        Ok(())
    }

    pub(super) fn lookup_name(&self, path: &str) -> Option<u64> {
        self.by_path.get(path).copied()
    }

    pub(super) fn identity(&self, ino: u64) -> Option<(uuid::Uuid, uuid::Uuid)> {
        self.by_ino.get(&ino).and_then(|record| record.fdb_identity)
    }

    pub(super) fn remove_name(&mut self, path: &str) {
        self.by_path.remove(path);
    }

    pub(super) fn named_in<'a>(&'a self, root: &'a str) -> impl Iterator<Item = u64> + 'a {
        self.by_path
            .iter()
            .filter_map(move |(path, ino)| within(path, root).then_some(*ino))
    }

    pub(super) fn rename(
        &mut self,
        from: &str,
        to: &str,
        original: Option<&BTreeSet<u64>>,
    ) -> Res<Vec<u64>> {
        let moved: Vec<_> = self
            .by_path
            .iter()
            .filter(|(path, ino)| {
                within(path, from) && original.is_none_or(|named| named.contains(ino))
            })
            .map(|(path, ino)| (format!("{to}{}", &path[from.len()..]), *ino))
            .collect();
        if moved.iter().any(|(_, ino)| !self.by_ino.contains_key(ino)) {
            return Err(libc::ESTALE);
        }
        let displaced = if original.is_some() {
            self.named_in(to).collect()
        } else {
            Vec::new()
        };
        self.by_path
            .retain(|path, _| !within(path, from) && !within(path, to));
        for (path, ino) in moved {
            self.by_ino.get_mut(&ino).expect("命名 inode 已核验").path = path.clone();
            self.by_path.insert(path, ino);
        }
        Ok(displaced)
    }

    #[cfg(test)]
    pub(super) fn identity_count(&self) -> usize {
        self.by_fdb_identity.len()
    }
}
