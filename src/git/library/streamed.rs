//! A blob written as it is read, as `git` streams one to the work tree
//! (`open_istream`): from its loose file, or from the entry of a pack that
//! is no delta. `git` reads a delta whole, and so does the program.

use std::io::{BufRead, Write};

use super::Repo;
use super::sizes::Copy;

/// How many bytes are inflated at a time.
const CHUNK: usize = 1 << 16;

/// A copy of a blob that can be read as it is inflated.
pub(super) enum Stream {
    /// Its loose file.
    Loose(std::fs::File),
    /// A pack, and where the data of the blob's entry starts in it.
    Packed(gix::odb::pack::data::File, u64),
}

impl Repo {
    /// The copy `git` reads of the blob `id`, of `size` bytes, where it
    /// can be read as it is inflated; `None` where it is read whole, as
    /// `git` reads it where it finds no copy to stream: an entry of a pack
    /// that is a delta, or one that is not the blob it was found to be, a
    /// copy that cannot be opened, or one the program does not look for,
    /// as beside an incremental multi-pack index.
    pub(super) fn stream_of(&self, id: gix::ObjectId, size: u64) -> Option<Stream> {
        match self.first_copy(id).ok()?? {
            Copy::Loose(path) => std::fs::File::open(path).ok().map(Stream::Loose),
            Copy::Packed(path, offset) => {
                let kind = self.inner.object_hash();
                let pack = gix::odb::pack::data::File::at(&path, kind).ok()?;
                let entry = pack.entry(offset).ok()?;
                let blob = entry.header == gix::odb::pack::data::entry::Header::Blob;
                (blob && entry.decompressed_size == size)
                    .then(|| Stream::Packed(pack, entry.data_offset))
            }
        }
    }
}

impl Stream {
    /// Writes the `size` bytes of the blob to `out` as they are inflated.
    /// An error leaves part of them written.
    pub(super) fn write_to(self, size: u64, out: &mut impl Write) -> std::io::Result<()> {
        let mut state = gix::zlib::Decompress::new();
        let mut buffer = vec![0; CHUNK];
        let mut left = size;
        match self {
            Self::Loose(file) => {
                let mut input = std::io::BufReader::with_capacity(CHUNK, file);
                // `<kind> <size>` and a NUL come first.
                let read = gix::zlib::stream::inflate::read(&mut input, &mut state, &mut buffer)?;
                let (kind, stated, header) = gix::objs::decode::loose_header(&buffer[..read])
                    .map_err(|_| corrupt("the header of a loose object cannot be read"))?;
                if kind != gix::objs::Kind::Blob || stated != size {
                    return Err(corrupt("a loose object is not the blob it was found to be"));
                }
                part(out, &buffer[header..read], &mut left)?;
                rest(&mut input, &mut state, &mut buffer, out, &mut left)
            }
            Self::Packed(pack, start) => {
                let end = pack.pack_end() as u64;
                let Some(mut input) = pack.entry_slice(start..end) else {
                    return Err(corrupt("a pack entry lies outside its pack"));
                };
                rest(&mut input, &mut state, &mut buffer, out, &mut left)
            }
        }
    }
}

/// Inflates what follows in `input` into `out`, the `left` bytes of it.
fn rest(
    input: &mut impl BufRead,
    state: &mut gix::zlib::Decompress,
    buffer: &mut [u8],
    out: &mut impl Write,
    left: &mut u64,
) -> std::io::Result<()> {
    loop {
        let read = gix::zlib::stream::inflate::read(input, state, buffer)?;
        if read == 0 {
            break;
        }
        part(out, &buffer[..read], left)?;
    }
    // The stream ends, its checksum read, where the blob does.
    let flush = gix::zlib::FlushDecompress::Finish;
    match (*left, state.decompress(&[], &mut [], flush)) {
        (0, Ok(gix::zlib::Status::StreamEnd)) => Ok(()),
        _ => Err(corrupt("a blob ends before its size")),
    }
}

/// Writes `bytes` to `out`, of the `left` bytes still to come.
fn part(out: &mut impl Write, bytes: &[u8], left: &mut u64) -> std::io::Result<()> {
    let length = bytes.len() as u64;
    if length > *left {
        return Err(corrupt("a blob goes on past its size"));
    }
    *left -= length;
    out.write_all(bytes)
}

fn corrupt(what: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitRepo;
    use crate::git::library::Purpose;

    /// Bytes that do not compress, the same for the same seed.
    fn noise(seed: u64, length: usize) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..length)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    /// What the blob `hex` streams as `size` bytes: `None` where it is read
    /// whole, an error where the stream breaks off.
    fn streamed(repo: &Repo, hex: &str, size: usize) -> Option<std::io::Result<Vec<u8>>> {
        let id = gix::ObjectId::from_hex(hex.as_bytes()).unwrap();
        let stream = repo.stream_of(id, size as u64)?;
        let mut out = Vec::new();
        Some(stream.write_to(size as u64, &mut out).map(|()| out))
    }

    /// A blob streams from its loose file, and from a pack entry that is no
    /// delta, as `git` stores it; a delta, a pack entry of another size, and
    /// an object that is not stored do not, and a loose file of another size
    /// breaks off.
    #[test]
    fn blobs_stream_from_loose_files_and_from_pack_entries_that_are_no_deltas() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = GitRepo::init_with_ref_files(root);
        let base = noise(1, 300_000);
        let mut alike = base.clone();
        alike[150_000] ^= 1;
        let alone = noise(2, 300_000);
        let blobs = [&base, &alike, &alone];
        let ids: Vec<String> = blobs
            .iter()
            .map(|content| {
                let output = git
                    .run_bytes(["hash-object", "-w", "--stdin"], Some(content.as_slice()))
                    .unwrap();
                String::from_utf8(output.stdout).unwrap().trim().to_owned()
            })
            .collect();

        let repo = Repo::open(root, Purpose::Unreplaced).unwrap();
        for (id, content) in ids.iter().zip(blobs) {
            let read = streamed(&repo, id, content.len()).unwrap().unwrap();
            assert!(read == *content);
            assert!(streamed(&repo, id, content.len() + 1).unwrap().is_err());
        }

        // The two alike in one pack, where one is a delta of the other, and
        // the third alone in another.
        let pack = |names: String| {
            let args = [
                "-c",
                "core.bigFileThreshold=512m",
                "pack-objects",
                "-q",
                "--window=10",
                "--depth=10",
                ".git/objects/pack/pack",
            ];
            git.run_bytes(args, Some(names.as_bytes())).unwrap();
        };
        pack(format!("{}\n{}\n", ids[0], ids[1]));
        pack(format!("{}\n", ids[2]));
        git.run(["prune-packed"]).unwrap();
        for id in &ids {
            let loose = root.join(".git/objects").join(&id[..2]).join(&id[2..]);
            assert!(!loose.exists(), "{id}");
        }

        let repo = Repo::open(root, Purpose::Unreplaced).unwrap();
        let alike_ones: Vec<Vec<u8>> = [0, 1]
            .iter()
            .filter_map(|at| streamed(&repo, &ids[*at], blobs[*at].len()))
            .map(|read| read.unwrap())
            .collect();
        assert_eq!(alike_ones.len(), 1, "one of the two is a delta");
        assert!(alike_ones[0] == base || alike_ones[0] == alike);
        let read = streamed(&repo, &ids[2], alone.len()).unwrap().unwrap();
        assert!(read == alone);
        assert!(streamed(&repo, &ids[2], alone.len() - 1).is_none());

        let hash = repo.inner.object_hash();
        let absent = gix::objs::compute_hash(hash, gix::objs::Kind::Blob, b"absent").unwrap();
        assert!(repo.stream_of(absent, 6).is_none());
    }

    /// A replaced blob streams the end of its replacements, as `git` reads
    /// it, and an unreplaced read its own content. Replacements that come
    /// back to the blob are past what `git` follows: nothing streams.
    #[test]
    fn a_replaced_blob_streams_what_the_library_reads() {
        if !crate::git::backend_tests::alone!() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = GitRepo::init_with_ref_files(root);
        let blobs: Vec<Vec<u8>> = (10..13).map(|seed| noise(seed, 1000)).collect();
        let ids: Vec<String> = blobs
            .iter()
            .map(|content| {
                let output = git
                    .run_bytes(["hash-object", "-w", "--stdin"], Some(content.as_slice()))
                    .unwrap();
                String::from_utf8(output.stdout).unwrap().trim().to_owned()
            })
            .collect();
        let read = |purpose, at: usize| {
            let repo = Repo::open(root, purpose).unwrap();
            streamed(&repo, &ids[at], 1000).map(|read| read.unwrap())
        };

        git.run(["replace", &ids[0], &ids[1]]).unwrap();
        assert!(read(Purpose::Replaced, 0) == Some(blobs[1].clone()));
        assert!(read(Purpose::Unreplaced, 0) == Some(blobs[0].clone()));

        git.run(["replace", &ids[1], &ids[2]]).unwrap();
        assert!(read(Purpose::Replaced, 0) == Some(blobs[2].clone()));
        assert!(read(Purpose::Replaced, 1) == Some(blobs[2].clone()));
        assert!(read(Purpose::Unreplaced, 0) == Some(blobs[0].clone()));

        let back = format!("refs/replace/{}", ids[2]);
        git.run(["update-ref", &back, &ids[0]]).unwrap();
        assert!(read(Purpose::Replaced, 0).is_none());
        assert!(read(Purpose::Unreplaced, 0) == Some(blobs[0].clone()));
    }

    /// A loose file cut short fails the write rather than give another
    /// content, and so does one cut before the checksum that ends its
    /// stream, though every byte of the blob is there.
    #[test]
    fn a_loose_blob_that_is_not_its_size_fails() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = GitRepo::init_with_ref_files(root);
        let content = noise(4, 200_000);
        let output = git
            .run_bytes(["hash-object", "-w", "--stdin"], Some(content.as_slice()))
            .unwrap();
        let hex = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        let path = root.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
        let id = gix::ObjectId::from_hex(hex.as_bytes()).unwrap();
        let size = content.len() as u64;

        let stored = std::fs::read(&path).unwrap();
        let repo = Repo::open(root, Purpose::Unreplaced).unwrap();
        let written = |repo: &Repo| {
            let stream = repo.stream_of(id, size).unwrap();
            let mut out = Vec::new();
            (stream.write_to(size, &mut out), out)
        };
        let (whole, out) = written(&repo);
        assert!(whole.is_ok() && out == content);

        for (kept, whole) in [(stored.len() / 2, false), (stored.len() - 4, true)] {
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, &stored[..kept]).unwrap();
            let (cut, out) = written(&repo);
            assert!(cut.is_err(), "{kept}");
            assert_eq!(out == content, whole, "{kept}");
        }
    }
}
