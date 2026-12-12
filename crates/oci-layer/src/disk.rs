//! A layer disk: a layer as a SquashFS image a VM driver attaches read-only
//! and the guest stacks with overlayfs.
//!
//! Its root holds a marker file (configured by [`DiskLayout::marker`]) that
//! names the layer's digest (`<digest>\n`), and the layer's tree under
//! [`DiskLayout::root`], with its deletions in overlayfs's form: a whiteout is
//! a character device 0/0. The SquashFS writer writes no extended attributes, so
//! an opaque directory cannot be marked as one; its disk whites out instead
//! every entry the layers below still show in it.
// NOTICE: `backhand` writes SquashFS in Rust on Linux and macOS alike, where
// no `mksquashfs` is required. Local derived disks are stored uncompressed
// under the zlib superblock ID (`ZLIB_COMPRESSION = 1`) so actor kernels skip
// single-threaded zlib decompression (`CONFIG_SQUASHFS_DECOMP_SINGLE=y`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::archive::{Entry, Index, Kind};
use crate::{Digest, Error, Result, io};

/// Writes SquashFS data blocks, fragments, and metadata blocks uncompressed
/// while keeping `SuperBlock.compressor = Compressor::Gzip` (`1`) and emitting
/// no compression options.
// NOTICE: this is a workaround. `backhand`'s v4 writer has no option to store
// blocks uncompressed, and Linux refuses to mount a superblock with
// compressor ID 0. So the superblock keeps zlib, and each block carries its
// uncompressed bit instead. `compress` returns one byte more than its input,
// and `backhand` stores a block uncompressed whenever the compressed bytes are
// longer than the input, at each place it compresses:
// Source: https://github.com/wcampbell0x2a/backhand/blob/v0.25.5/backhand/src/v4/data.rs#L291-L302 (data blocks)
// Source: https://github.com/wcampbell0x2a/backhand/blob/v0.25.5/backhand/src/v4/data.rs#L330-L342 (fragments)
// Source: https://github.com/wcampbell0x2a/backhand/blob/v0.25.5/backhand/src/v4/data.rs#L212-L226 (fragments copied from a reader)
// Source: https://github.com/wcampbell0x2a/backhand/blob/v0.25.5/backhand/src/v4/metadata.rs#L78-L88 (metadata blocks)
// The writer emits compression options only when the compressor has some
// (https://github.com/wcampbell0x2a/backhand/blob/v0.25.5/backhand/src/v4/filesystem/writer.rs#L747).
// The tests `disk_write_stores_compressible_data_blocks_uncompressed` and
// `disk_write_stores_fragments_and_metadata_uncompressed` fail if a newer
// `backhand` stores these blocks another way. Remove the workaround when
// `backhand` can write uncompressed blocks itself.
// Source: https://github.com/torvalds/linux/blob/v6.18/fs/squashfs/squashfs_fs.h#L106-L118
// (`SQUASHFS_COMPRESSED_BIT` marks an uncompressed metadata block,
// `SQUASHFS_COMPRESSED_BIT_BLOCK` an uncompressed data block or fragment) and
// https://github.com/torvalds/linux/blob/v6.18/fs/squashfs/squashfs_fs.h#L234
// (`ZLIB_COMPRESSION`).
// Source: https://github.com/torvalds/linux/blob/v6.18/fs/squashfs/decompressor.c#L60-L84
// and https://github.com/torvalds/linux/blob/v6.18/fs/squashfs/super.c#L169-L174
// (ID 0 finds the unsupported "unknown" decompressor, and the mount fails).
// Source: https://github.com/torvalds/linux/blob/v6.18/fs/squashfs/block.c#L364-L372
// (`squashfs_read_data` decompresses only a block without the uncompressed
// bit, and copies the others).
// NOTICE: the disks stay on this machine, so the time to write and read them
// matters more than their size. `backhand` compresses `Gzip` without options
// at level 9 on one thread
// (https://github.com/wcampbell0x2a/backhand/blob/v0.25.5/backhand/src/v4/compressor.rs#L352-L354),
// and both actor kernels decompress SquashFS on one thread
// (`CONFIG_SQUASHFS_DECOMP_SINGLE=y` in `images/kernel/firecracker-6.18.config`
// and `images/kernel/containerization-arm64.config`).
struct UncompressedAsGzip;

impl backhand::compression::CompressionAction for UncompressedAsGzip {
  type Error = backhand::BackhandError;
  type Compressor = backhand::compression::Compressor;
  type FilesystemCompressor = backhand::FilesystemCompressor;
  type SuperBlock = backhand::SuperBlock;

  fn decompress(&self, bytes: &[u8], out: &mut Vec<u8>, compressor: Self::Compressor) -> std::result::Result<(), Self::Error> {
    backhand::compression::DefaultCompressor.decompress(bytes, out, compressor)
  }

  fn compress(&self, bytes: &[u8], _fc: Self::FilesystemCompressor, _block_size: u32) -> std::result::Result<Vec<u8>, Self::Error> {
    // Returning more bytes than the input triggers `backhand`'s uncompressed
    // block, fragment, and metadata storage path.
    Ok(vec![0u8; bytes.len() + 1])
  }
}

static UNCOMPRESSED_AS_GZIP: UncompressedAsGzip = UncompressedAsGzip;

/// The file name suffix of a disk that [`uncompressed_writer`] writes. The
/// zlib-compressed disks of an older needy end in `.squashfs` alone, so a
/// cache can tell them apart and remove them.
pub const RAW_DISK_SUFFIX: &str = "-raw.squashfs";

/// Returns a SquashFS writer that stores blocks uncompressed under
/// `ZLIB_COMPRESSION` (`1`), shared by layer disks and VM guest disks.
pub fn uncompressed_writer<'a, 'b, 'c>() -> backhand::FilesystemWriter<'a, 'b, 'c> {
  let mut fs = backhand::FilesystemWriter::default();
  fs.set_kind(backhand::kind::Kind::new_v4(&UNCOMPRESSED_AS_GZIP));
  // NOTICE: `FilesystemCompressor::new` refuses only LZ4 without options
  // (https://github.com/wcampbell0x2a/backhand/blob/v0.25.5/backhand/src/v4/filesystem/writer.rs#L1031-L1039),
  // so this cannot fail.
  let gzip =
    backhand::FilesystemCompressor::new(backhand::compression::Compressor::Gzip, None).expect("gzip compressor without options is valid");
  fs.set_compressor(gzip);
  fs.set_root_mode(0o755);
  fs
}

/// Paths inside the generated SquashFS image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskLayout<'a> {
  /// File at the SquashFS root holding `<digest>\n` (e.g. `"layer-digest"`).
  pub marker: &'a str,
  /// Directory at the SquashFS root holding the layer's filesystem tree (e.g. `"root"`).
  pub root: &'a str,
}

/// What the layers below a layer show: each visible path, and whether it is
/// a directory.
#[derive(Debug, Default)]
pub struct Below {
  view: BTreeMap<PathBuf, bool>,
}

impl Below {
  /// Puts `layer` on top of the layers so far, as overlayfs (and an OCI
  /// runtime) would: its whiteouts and opaque directories hide what is
  /// below, then its entries show.
  pub fn stack(&mut self, layer: &Index) {
    for removed in &layer.whiteouts {
      self.remove(removed, true);
    }
    for dir in &layer.opaque {
      self.remove(dir, false);
    }
    for (at, entry) in &layer.entries {
      if !entry.is_dir() {
        self.remove(at, false);
      }
      for parent in at.ancestors().skip(1).filter(|parent| !parent.as_os_str().is_empty()) {
        self.view.entry(parent.to_path_buf()).or_insert(true);
      }
      self.view.insert(at.clone(), entry.is_dir());
    }
  }

  /// Hides what is under `at`, and `at` itself with `itself`.
  fn remove(&mut self, at: &Path, itself: bool) {
    let hidden: Vec<_> = self.descendants(at).filter(|(path, _)| itself || path.as_path() != at).map(|(path, _)| path.clone()).collect();
    for path in hidden {
      self.view.remove(&path);
    }
  }

  /// `at` and every visible path under it, in order.
  // NOTICE: a `PathBuf` orders by components, so a path's descendants come
  // right after it, before any sibling (`a`, `a/b`, `a-b`).
  fn descendants<'a>(&'a self, at: &'a Path) -> impl Iterator<Item = (&'a PathBuf, &'a bool)> + 'a {
    self.view.range(at.to_path_buf()..).take_while(move |(path, _)| path.starts_with(at))
  }
}

/// Whether `layer`'s disk depends on the layers below it: it has an opaque
/// directory, or puts a directory back where it removed one.
pub fn hides_below(layer: &Index) -> bool {
  !layer.opaque.is_empty() || layer.whiteouts.iter().any(|removed| layer.entries.get(removed).is_some_and(Entry::is_dir))
}

enum Node {
  Entry(Entry),
  Whiteout,
}

/// Writes the disk of `layer`, whose digest is `digest`, over the layers
/// `below`, using `layout`, to `path`: staged beside it, then renamed.
pub fn write(layer: &Index, digest: &Digest, below: &Below, layout: &DiskLayout<'_>, path: &Path) -> Result<()> {
  let mut tree = BTreeMap::new();
  for at in layer.entries.keys() {
    // SquashFS has hard links, but `backhand` writes none: a hard link is
    // written as a copy, whose blocks the writer stores once.
    tree.insert(at.clone(), Node::Entry(layer.resolve(at)?));
  }
  let mut opaque: BTreeSet<PathBuf> = layer.opaque.clone();
  for removed in &layer.whiteouts {
    match layer.entries.get(removed) {
      // Removed from below and put back as a directory in this layer: what
      // it had below stays hidden, as under an opaque directory.
      Some(entry) if entry.is_dir() => {
        opaque.insert(removed.clone());
      }
      Some(_) => {}
      None => {
        tree.insert(removed.clone(), Node::Whiteout);
      }
    }
  }
  for dir in &opaque {
    expand(&mut tree, below, dir);
  }

  let failed = |message: String| Error::Invalid(format!("cannot write the layer disk {}: {message}", path.display()));
  let mut fs = uncompressed_writer();
  let root_owned = |mode| backhand::NodeHeader::new(mode, 0, 0, 0);
  let marker = format!("{digest}\n").into_bytes();
  fs.push_file(std::io::Cursor::new(marker), layout.marker, root_owned(0o644)).map_err(|e| failed(e.to_string()))?;
  fs.push_dir(layout.root, root_owned(0o755)).map_err(|e| failed(e.to_string()))?;
  for (at, node) in tree {
    let target = Path::new(layout.root).join(&at);
    let pushed = match node {
      Node::Whiteout => fs.push_char_device(0, &target, root_owned(0)),
      Node::Entry(entry) => {
        // A layer may leave out a directory it only adds to.
        if let Some(parent) = target.parent() {
          fs.push_dir_all(parent, root_owned(0o755)).map_err(|e| failed(format!("{}: {e}", at.display())))?;
        }
        let header = header(&entry).map_err(|why| failed(format!("{}: {why}", at.display())))?;
        match entry.kind {
          Kind::File(data) => fs.push_file(data.reader(), &target, header),
          Kind::Dir => fs.push_dir(&target, header),
          Kind::Symlink(link) => fs.push_symlink(link, &target, header),
          Kind::Char(major, minor) => fs.push_char_device(device_number(major, minor), &target, header),
          Kind::Block(major, minor) => fs.push_block_device(device_number(major, minor), &target, header),
          Kind::Fifo => fs.push_fifo(&target, header),
          Kind::Hardlink(_) => unreachable!("hard links are resolved above"),
        }
      }
    };
    pushed.map_err(|e| failed(format!("{}: {e}", at.display())))?;
  }
  let dir = path.parent().expect("a disk path has a directory");
  let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(io(dir.display()))?;
  fs.write(staged.as_file_mut()).map_err(|e| failed(e.to_string()))?;
  staged.persist(path).map_err(|e| io(path.display())(e.error))?;
  Ok(())
}

/// Whites out, under the opaque directory `dir`, every entry `below` shows
/// that `tree` does not replace, and goes on into a directory `tree` keeps
/// over one below, which overlayfs would otherwise merge.
fn expand(tree: &mut BTreeMap<PathBuf, Node>, below: &Below, dir: &Path) {
  let children: Vec<(PathBuf, bool)> =
    below.descendants(dir).filter(|(path, _)| path.parent() == Some(dir)).map(|(path, is_dir)| (path.clone(), *is_dir)).collect();
  for (child, was_dir) in children {
    match tree.get(&child) {
      None => {
        tree.insert(child, Node::Whiteout);
      }
      Some(Node::Entry(entry)) if entry.is_dir() && was_dir => expand(tree, below, &child),
      Some(_) => {}
    }
  }
}

fn header(entry: &Entry) -> std::result::Result<backhand::NodeHeader, String> {
  let id = |id: u64, what: &str| u32::try_from(id).map_err(|_| format!("its {what} {id} does not fit SquashFS's 32 bits"));
  // NOTICE: SquashFS keeps 32-bit times; a later time is kept as the
  // latest it can hold.
  let mtime = u32::try_from(entry.mtime).unwrap_or(u32::MAX);
  Ok(backhand::NodeHeader::new((entry.mode & 0o7777) as u16, id(entry.uid, "uid")?, id(entry.gid, "gid")?, mtime))
}

/// A device number as SquashFS stores it: Linux's `new_encode_dev`, which
/// the kernel's SquashFS reader decodes with `new_decode_dev`.
// Source: https://github.com/torvalds/linux/blob/v6.18/include/linux/kdev_t.h
// (`new_encode_dev`); https://github.com/torvalds/linux/blob/v6.18/fs/squashfs/inode.c
// (`squashfs_read_inode`, `SQUASHFS_CHRDEV_TYPE`).
fn device_number(major: u32, minor: u32) -> u32 {
  (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}
