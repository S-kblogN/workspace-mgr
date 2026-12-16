//! The kind, the size and the size on disk of objects, as `git cat-file
//! --batch-check='%(objectname) %(objecttype) %(objectsize)
//! %(objectsize:disk)'` gives them.
//!
//! The size on disk is the one of the copy `git` finds first. As Git 2.54
//! looks, each object directory is asked in turn, the repository's own
//! first: its multi-pack index, then its other packs, the newer before the
//! older and the one an object was last found in first, then its loose
//! file. A pack entry's size is the distance to the next entry of its pack,
//! or to the pack's trailing checksum. Git before 2.54 asked every pack of
//! every directory before any loose file, and put packs of one second in
//! the reverse order of their directory; where that tells a copy apart,
//! the sizes here are the ones of Git 2.54.

use std::cell::{Cell, OnceCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::super::ObjectSize;
use super::{Lib, Repo, failed, kind_name, unsupported};
use crate::error::Result;

/// How many replacements `git` follows for one object.
const REPLACE_DEPTH: usize = 5;

/// One pack as `git` keeps it in its list.
struct Pack {
    index: PathBuf,
    size: u64,
    modified: i64,
    opened: OnceCell<gix::odb::pack::index::File>,
    /// The offsets of its entries in order.
    offsets: OnceCell<Vec<u64>>,
    /// Whether it was given the time of now for an object written.
    freshened: Cell<bool>,
}

impl Pack {
    fn at(index: PathBuf) -> Option<Self> {
        let metadata = std::fs::metadata(index.with_extension("pack")).ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            index,
            size: metadata.len(),
            modified: modified_seconds(&metadata),
            opened: OnceCell::new(),
            offsets: OnceCell::new(),
            freshened: Cell::new(false),
        })
    }

    /// The file of the pack itself.
    fn pack_file(&self) -> PathBuf {
        self.index.with_extension("pack")
    }

    /// Whether it is a cruft pack, which keeps the times of unreachable
    /// objects in a file beside it, and which `git` does not freshen.
    fn cruft(&self) -> bool {
        self.index.with_extension("mtimes").exists()
    }

    fn opened(&self, kind: gix::hash::Kind) -> Result<&gix::odb::pack::index::File> {
        if let Some(opened) = self.opened.get() {
            return Ok(opened);
        }
        let opened = gix::odb::pack::index::File::at(&self.index, kind).lib()?;
        Ok(self.opened.get_or_init(|| opened))
    }

    /// The offset of `id` in this pack; `None` for an object it lacks.
    fn offset(&self, id: &gix::oid, kind: gix::hash::Kind) -> Result<Option<u64>> {
        let index = match self.opened(kind) {
            Ok(index) => index,
            // A pack that a repack removed since it was listed is passed
            // over, as `git` passes over a pack whose index it cannot open.
            Err(_) if !self.index.exists() => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(index
            .lookup(id)
            .map(|entry| index.pack_offset_at_index(entry)))
    }

    /// The bytes the entry at `offset` takes in this pack.
    fn entry_size(&self, offset: u64, kind: gix::hash::Kind) -> Result<u64> {
        let offsets = match self.offsets.get() {
            Some(offsets) => offsets,
            None => {
                let sorted = self.opened(kind)?.sorted_offsets();
                self.offsets.get_or_init(|| sorted)
            }
        };
        let end = match offsets.binary_search(&offset) {
            Ok(at) => offsets
                .get(at + 1)
                .copied()
                .unwrap_or_else(|| self.size.saturating_sub(kind.len_in_bytes() as u64)),
            Err(_) => {
                return failed(format!(
                    "could not find object at offset {offset} in pack {}",
                    self.index.with_extension("pack").display()
                ));
            }
        };
        Ok(end.saturating_sub(offset))
    }
}

#[cfg(unix)]
fn modified_seconds(metadata: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    metadata.mtime()
}

#[cfg(not(unix))]
fn modified_seconds(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs() as i64)
}

/// The multi-pack index of an object directory, with the packs it names.
struct Midx {
    file: gix::odb::pack::multi_index::File,
    directory: PathBuf,
    packs: HashMap<u32, Option<Pack>>,
}

/// One object directory as `git` asks it.
pub(super) struct Store {
    objects: PathBuf,
    midx: Option<Midx>,
    /// The packs its multi-pack index does not name, the one an object was
    /// last found in first.
    packs: Vec<Pack>,
}

/// The copy of an object `git` finds first: the entry of a pack, at an
/// offset, or a loose file.
enum Found<'a> {
    Packed(&'a Pack, u64),
    Loose(PathBuf, std::fs::Metadata),
}

/// Where an object is read from: a pack file and the offset of the
/// object's entry in it, or a loose file.
pub(super) enum Copy {
    Packed(PathBuf, u64),
    Loose(PathBuf),
}

/// Where the packs of an object directory hold an object.
enum InPack {
    /// In the pack of this number in the multi-pack index, at an offset.
    Indexed(u32, u64),
    /// In the first of the other packs, at an offset.
    Listed(u64),
}

impl Store {
    /// Where the packs of this directory hold `id`, as `git` looks: its
    /// multi-pack index, then its other packs, the one `id` is found in
    /// moved to the front.
    fn in_packs(&mut self, id: &gix::oid, kind: gix::hash::Kind) -> Result<Option<InPack>> {
        if let Some(midx) = self.midx.as_mut()
            && let Some(entry) = midx.file.lookup(id)
        {
            let (pack, offset) = midx.file.pack_id_and_pack_offset_at_index(entry).lib()?;
            let directory = &midx.directory;
            let names = midx.file.index_names();
            let found = midx.packs.entry(pack).or_insert_with(|| {
                names
                    .get(pack as usize)
                    .and_then(|name| Pack::at(directory.join(name)))
            });
            if found.is_some() {
                return Ok(Some(InPack::Indexed(pack, offset)));
            }
        }
        for at in 0..self.packs.len() {
            if let Some(offset) = self.packs[at].offset(id, kind)? {
                let pack = self.packs.remove(at);
                self.packs.insert(0, pack);
                return Ok(Some(InPack::Listed(offset)));
            }
        }
        Ok(None)
    }

    /// The pack `found` names, and the offset in it.
    fn pack(&self, found: &InPack) -> (&Pack, u64) {
        match *found {
            InPack::Indexed(pack, offset) => {
                let indexed = self
                    .midx
                    .as_ref()
                    .and_then(|midx| midx.packs.get(&pack)?.as_ref());
                (indexed.expect("a pack an object was found in"), offset)
            }
            InPack::Listed(offset) => (&self.packs[0], offset),
        }
    }
}

/// `freshen_file`: the file at `path` given the time of now, as
/// `utime(path, NULL)` gives it; `false` where that cannot be done.
fn touched(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let now = std::time::SystemTime::now();
    let times = std::fs::FileTimes::new()
        .set_accessed(now)
        .set_modified(now);
    file.set_times(times).is_ok()
}

fn file_name(path: &Path) -> Vec<u8> {
    path.file_stem()
        .map(|stem| stem.as_encoded_bytes().to_vec())
        .unwrap_or_default()
}

impl Repo {
    /// The object directories in the order `git` asks them.
    pub(super) fn stores(&self) -> Result<Vec<Store>> {
        let store = self.inner.objects.store_ref();
        let mut directories = vec![store.path().to_path_buf()];
        directories.extend(store.alternate_db_paths().lib()?);
        let multi = self
            .facts()
            .boolean("core.multiPackIndex")
            .or_else(failed)?
            .unwrap_or(true);
        let mut stores = Vec::new();
        for objects in directories {
            let directory = objects.join("pack");
            if multi && directory.join("multi-pack-index.d").exists() {
                return unsupported(format!(
                    "an incremental multi-pack index in {}",
                    directory.display()
                ));
            }
            let mut covered: HashSet<Vec<u8>> = HashSet::new();
            let mut midx = None;
            let index = directory.join("multi-pack-index");
            if multi && index.is_file() {
                let file = gix::odb::pack::multi_index::File::at(&index, None).lib()?;
                covered.extend(file.index_names().iter().map(|name| file_name(name)));
                midx = Some(Midx {
                    file,
                    directory: directory.clone(),
                    packs: HashMap::new(),
                });
            }
            let mut packs: Vec<Pack> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&directory) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let named = path.extension().is_some_and(|extension| extension == "idx");
                    if named
                        && !covered.contains(&file_name(&path))
                        && let Some(pack) = Pack::at(path)
                    {
                        packs.push(pack);
                    }
                }
            }
            // The newer before the older; packs of one second stay in the
            // order of their directory.
            packs.sort_by_key(|pack| std::cmp::Reverse(pack.modified));
            stores.push(Store {
                objects,
                midx,
                packs,
            });
        }
        Ok(stores)
    }

    /// The object `git` reads for `id`: the end of its replacements.
    fn replaced_by(
        &self,
        id: gix::ObjectId,
        replacements: &HashMap<gix::ObjectId, gix::ObjectId>,
    ) -> Result<gix::ObjectId> {
        let mut current = id;
        for _ in 0..REPLACE_DEPTH {
            match replacements.get(&current) {
                Some(next) => current = *next,
                None => return Ok(current),
            }
        }
        failed(format!("replace depth too high for object {id}"))
    }

    /// The copy of `id` that `git` finds first, which moves a pack it was
    /// found in to the front of its directory's packs; `None` for an
    /// object that is not stored.
    fn found<'a>(&self, stores: &'a mut [Store], id: &gix::oid) -> Result<Option<Found<'a>>> {
        let kind = self.inner.object_hash();
        let hex = id.to_hex().to_string();
        for store in stores {
            if let Some(found) = store.in_packs(id, kind)? {
                let (pack, offset) = store.pack(&found);
                return Ok(Some(Found::Packed(pack, offset)));
            }
            let loose = store.objects.join(&hex[..2]).join(&hex[2..]);
            if let Ok(metadata) = std::fs::symlink_metadata(&loose) {
                return Ok(Some(Found::Loose(loose, metadata)));
            }
        }
        Ok(None)
    }

    /// The size on disk of the copy of `id` that `git` finds first; `None`
    /// for an object that is not stored.
    fn disk_size(&self, stores: &mut [Store], id: &gix::oid) -> Result<Option<u64>> {
        let kind = self.inner.object_hash();
        match self.found(stores, id)? {
            Some(Found::Packed(pack, offset)) => pack.entry_size(offset, kind).map(Some),
            Some(Found::Loose(_, metadata)) => Ok(Some(metadata.len())),
            None => Ok(None),
        }
    }

    /// The copy `git` reads of the object `id`, through its replacements
    /// unless the repository is read without them; `None` for an object
    /// that is not stored, and for one whose replacement is replaced again:
    /// `git` follows that one too, where the library's reads stop at the
    /// first.
    pub(super) fn first_copy(&self, id: gix::ObjectId) -> Result<Option<Copy>> {
        let real = match self.inner.objects.ignore_replacements {
            true => id,
            false => {
                let replacements: HashMap<gix::ObjectId, gix::ObjectId> =
                    self.inner.objects.store_ref().replacements().collect();
                let real = self.replaced_by(id, &replacements)?;
                if replacements.get(&id).is_some_and(|first| *first != real) {
                    return Ok(None);
                }
                real
            }
        };
        let mut stores = self.stores()?;
        Ok(match self.found(&mut stores, &real)? {
            Some(Found::Packed(pack, offset)) => Some(Copy::Packed(pack.pack_file(), offset)),
            Some(Found::Loose(path, _)) => Some(Copy::Loose(path)),
            None => None,
        })
    }

    /// The kind, the size and the size on disk of each object, in order,
    /// as `git cat-file --batch-check` gives them: through replace refs,
    /// the empty tree as one `git` always has, of no size on disk. An
    /// object that is not stored is an error.
    pub(in crate::git) fn object_sizes(&self, oids: &[String]) -> Result<Vec<ObjectSize>> {
        let replacements: HashMap<gix::ObjectId, gix::ObjectId> =
            self.inner.objects.store_ref().replacements().collect();
        let empty_tree = gix::ObjectId::empty_tree(self.inner.object_hash());
        let mut stores = self.stores()?;
        let mut sizes = Vec::with_capacity(oids.len());
        for hex in oids {
            let Some(id) = self.id(hex) else {
                return failed(format!("invalid Git object ID {hex:?}"));
            };
            let real = self.replaced_by(id, &replacements)?;
            let size = |kind: &str, size: u64, disk_size: u64| ObjectSize {
                oid: id.to_hex().to_string(),
                kind: kind.to_owned(),
                size,
                disk_size,
            };
            if real == empty_tree {
                sizes.push(size("tree", 0, 0));
                continue;
            }
            let mut disk = self.disk_size(&mut stores, &real)?;
            if disk.is_none() {
                // `git` lists the packs anew before it calls an object
                // missing (`reprepare_packed_git`): a repack may have run
                // since they were listed.
                stores = self.stores()?;
                disk = self.disk_size(&mut stores, &real)?;
            }
            let header = match disk {
                Some(_) => self.header(real)?,
                None => None,
            };
            match (header, disk) {
                (Some(header), Some(disk)) => {
                    sizes.push(size(kind_name(header.kind()), header.size(), disk));
                }
                _ => return self.missing(id),
            }
        }
        Ok(sizes)
    }
}

impl Repo {
    /// `freshen_packed_object`, then `freshen_loose_object`, as
    /// `write_object_file` tries them for an object stored already: the
    /// pack `git` finds `id` in first is given the time of now, once,
    /// unless it is a cruft pack; else the loose file of the first object
    /// directory that holds one whose time can be set. `false` where
    /// neither could be freshened, for which `git` writes the object anew:
    /// so are packs that cannot be read here, an incremental multi-pack
    /// index among them, since a new loose copy keeps the object as well.
    pub(super) fn freshened(&self, id: &gix::oid) -> bool {
        let kind = self.inner.object_hash();
        let mut kept = self.freshening.borrow_mut();
        let stores = kept.get_or_insert_with(|| self.stores().unwrap_or_default());
        for store in stores.iter_mut() {
            let found = match store.in_packs(id, kind) {
                Ok(Some(found)) => found,
                Ok(None) => continue,
                Err(_) => break,
            };
            // `git` asks the first pack it finds the object in alone.
            let (pack, _) = store.pack(&found);
            if pack.freshened.get() {
                return true;
            }
            if !pack.cruft() && touched(&pack.pack_file()) {
                pack.freshened.set(true);
                return true;
            }
            break;
        }
        let store = self.inner.objects.store_ref();
        let mut directories = vec![store.path().to_path_buf()];
        directories.extend(store.alternate_db_paths().unwrap_or_default());
        let hex = id.to_hex().to_string();
        directories.iter().any(|objects| {
            let loose = objects.join(&hex[..2]).join(&hex[2..]);
            loose.exists() && touched(&loose)
        })
    }
}
