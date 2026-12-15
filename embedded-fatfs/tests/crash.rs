//! Power loss at any point in an operation.
//!
//! Each test runs an operation on a volume behind a [`BufStream`], as on an SD card, and records each block that reaches
//! the device. It then writes these blocks to a copy of the volume one at a time, and examines the volume after each
//! one, as if the power went at that point.
//!
//! The free space of the volume is full of stale data, as on a used card, so a cluster that becomes part of a directory
//! before it is zeroed shows up as a set of nonsense entries.

mod corpus;

use std::cell::RefCell;
use std::rc::Rc;

use aligned::{Aligned, A4};
use block_device_adapters::BufStream;
use block_device_driver::BlockDevice;
use embedded_fatfs::{Error, FsOptions, LossyOemCpConverter, NullTimeProvider};
use embedded_io_async::{ErrorKind, Read, Seek, SeekFrom, Write};

use corpus::formatted_fs::{file_content, format_and_mount, TOTAL_BYTES};
use corpus::verify::{check_structure, Problem};
use corpus::{mount, Fat32Image};

const BLOCK: usize = 512;

/// Every file on the volume before an operation, with its size
const FILES: &[(&str, usize)] = &[("LOG.BIN", 2000), ("DIR/SUB/readings from today.csv", 700)];

/// A block device in memory that records each block written to it, in order
struct Recorder {
    bytes: Vec<u8>,
    writes: Rc<RefCell<Vec<(usize, [u8; BLOCK])>>>,
}

impl BlockDevice<BLOCK> for Recorder {
    type Error = ErrorKind;
    type Align = A4;

    async fn read(&mut self, address: u32, data: &mut [Aligned<A4, [u8; BLOCK]>]) -> Result<(), ErrorKind> {
        let blocks = self.bytes.chunks_exact(BLOCK).skip(address as usize);
        for (block, stored) in data.iter_mut().zip(blocks) {
            block.copy_from_slice(stored);
        }
        Ok(())
    }

    async fn write(&mut self, address: u32, data: &[Aligned<A4, [u8; BLOCK]>]) -> Result<(), ErrorKind> {
        for (i, block) in data.iter().enumerate() {
            let offset = (address as usize + i) * BLOCK;
            self.bytes[offset..offset + BLOCK].copy_from_slice(&block[..]);
            self.writes.borrow_mut().push((offset, **block));
        }
        Ok(())
    }

    async fn size(&mut self) -> Result<u64, ErrorKind> {
        Ok(self.bytes.len() as u64)
    }
}

type Fs = embedded_fatfs::FileSystem<BufStream<Recorder, BLOCK>, NullTimeProvider, LossyOemCpConverter>;

struct Volume {
    before: Fat32Image,
    writes: Rc<RefCell<Vec<(usize, [u8; BLOCK])>>>,
    fs: Fs,
}

impl Volume {
    /// A volume with [`FILES`] on it, mounted, with nothing recorded yet
    async fn new() -> Self {
        let (fs, buffer) = format_and_mount(vec![0x41; TOTAL_BYTES as usize]).await;
        {
            let root = fs.root_dir();
            for dir in ["DIR", "DIR/SUB", "OTHER"] {
                root.create_dir(dir).await.unwrap();
            }
            for &(path, len) in FILES {
                let mut file = root.create_file(path).await.unwrap();
                file.write_all(&file_content(path, len)).await.unwrap();
                file.flush().await.unwrap();
            }
            // Computes the free cluster count, so FSInfo holds a known one
            fs.stats().await.unwrap();
        }
        fs.unmount().await.unwrap();
        let before = Fat32Image::parse(buffer.borrow().clone());
        assert_eq!(check_structure(&before), []);

        let writes = Rc::default();
        let device = Recorder {
            bytes: before.as_bytes().to_vec(),
            writes: Rc::clone(&writes),
        };
        let options = FsOptions::new().time_provider(NullTimeProvider::new());
        let fs = Fs::new(BufStream::new(device), options).await.unwrap();

        Self { before, writes, fs }
    }

    /// The volume as a power loss after each recorded block would leave it, having checked that it can be repaired.
    ///
    /// Problems for which `allowed` returns true are accepted too.
    async fn crashes(self, allowed: fn(&Problem) -> bool) -> Vec<Crash> {
        self.fs.unmount().await.unwrap();

        let writes = self.writes.borrow();
        assert!(!writes.is_empty());
        let mut img = self.before;
        let mut crashes = Vec::new();
        for (i, (offset, block)) in writes.iter().enumerate() {
            img.write(*offset as u64, block);
            let at = format!("after block {} of {}", i + 1, writes.len());

            let problems = check_structure(&img);
            if !is_dirty(&img) {
                assert_eq!(problems, [], "{at}, on a volume marked clean");
            }
            let serious: Vec<_> = problems.iter().filter(|p| !is_harmless(p) && !allowed(p)).collect();
            assert!(serious.is_empty(), "{at}: {serious:#?}");

            let (fs, _) = mount(&img).await;
            let mut files = Vec::new();
            for path in PATHS {
                files.push((*path, read_file(&fs, path).await));
            }

            // A repair keeps every file that was there, though only one of the two entries that a rename leaves
            let (repaired, report) = corpus::repair(&img).await;
            assert_eq!((report.unrepaired, report.shortened_directories), (0, 0), "{at}");
            let (fs, _) = mount(&repaired).await;
            for (path, content) in &files {
                let after = read_file(&fs, path).await;
                let second_entry = report.removed_entries == 1 && after.is_none();
                assert!(after == *content || second_entry, "{at}: the repair changed {path}");
            }
            crashes.push(Crash { at, files });
        }
        assert_eq!(check_structure(&img), [], "after the operation");

        crashes
    }
}

/// Every path a test looks at after a crash: each of [`FILES`], and each place an operation moves one to
const PATHS: &[&str] = &[
    "LOG.BIN",
    "DIR/SUB/readings from today.csv",
    "OTHER/renamed log.bin",
    "OTHER/MOVED/readings from today.csv",
];

struct Crash {
    /// Which block was the last to reach the device
    at: String,
    /// What each of [`PATHS`] holds, or `None` if it does not exist
    files: Vec<(&'static str, Option<Vec<u8>>)>,
}

impl Crash {
    fn content(&self, path: &str) -> Option<&[u8]> {
        let (_, content) = self.files.iter().find(|(p, _)| *p == path).expect("in PATHS");
        content.as_deref()
    }

    /// Asserts that `path` holds what it did before the operation
    fn assert_intact(&self, path: &str) {
        assert!(
            self.content(path) == Some(&original(path)[..]),
            "{}: {path} changed",
            self.at
        );
    }
}

/// What the file at `path` holds before an operation
fn original(path: &str) -> Vec<u8> {
    let &(_, len) = FILES.iter().find(|(p, _)| *p == path).expect("in FILES");
    file_content(path, len)
}

/// Whether the volume is marked as one to check, which it must be from before the first change until after the last
fn is_dirty(img: &Fat32Image) -> bool {
    img.read(0x41, 1)[0] & 1 != 0
}

/// Whether a disk check repairs `problem` without any loss, as it only wastes space until then
fn is_harmless(problem: &Problem) -> bool {
    matches!(
        problem,
        Problem::LostCluster { .. }
            | Problem::ChainExceedsSize { .. }
            | Problem::OrphanLfn { .. }
            | Problem::FatMirrorMismatch { .. }
            | Problem::FsInfoFreeCount { .. }
    )
}

/// Whether `problem` is one of two entries for one file or directory, which `rename` leaves until it deletes the old one
/// rather than risk neither being there
fn is_second_entry(problem: &Problem) -> bool {
    matches!(
        problem,
        // The checker stops at the first cluster that it already found, so the second chain also looks too short
        Problem::CrossLinked { .. } | Problem::SizeExceedsChain { .. } | Problem::WrongDotEntry { .. }
    )
}

async fn read_file(fs: &corpus::FileSystem, path: &str) -> Option<Vec<u8>> {
    let mut file = match fs.root_dir().open_file(path).await {
        Ok(file) => file,
        Err(Error::NotFound) => return None,
        Err(err) => panic!("{path}: {err:?}"),
    };
    let mut content = vec![0; file.size().unwrap() as usize];
    file.read_exact(&mut content).await.unwrap();
    Some(content)
}

#[tokio::test]
async fn creating_a_file() {
    let volume = Volume::new().await;
    let root = volume.fs.root_dir();
    let mut file = root.create_file("a new file.txt").await.unwrap();
    file.write_all(&[0x5A; 3 * BLOCK]).await.unwrap();
    file.flush().await.unwrap();
    drop((file, root));

    for crash in volume.crashes(|_| false).await {
        crash.assert_intact("LOG.BIN");
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

#[tokio::test]
async fn creating_a_directory() {
    let volume = Volume::new().await;
    volume.fs.root_dir().create_dir("DIR/a new directory").await.unwrap();

    for crash in volume.crashes(|_| false).await {
        crash.assert_intact("LOG.BIN");
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

/// A block reaches the device as soon as its last entry is written, without waiting for a flush. The cluster that this
/// entry points at must be allocated by then.
#[tokio::test]
async fn creating_directories_until_a_block_is_full() {
    let volume = Volume::new().await;
    let dir = volume.fs.root_dir().open_dir("OTHER").await.unwrap();
    for i in 0..20 {
        dir.create_dir(&format!("D{i}")).await.unwrap();
    }
    drop(dir);

    for crash in volume.crashes(|_| false).await {
        crash.assert_intact("LOG.BIN");
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

/// A cluster must be zeroed before it is part of a directory, or its stale data is read as entries.
#[tokio::test]
async fn growing_a_directory() {
    let volume = Volume::new().await;
    let dir = volume.fs.root_dir().open_dir("DIR/SUB").await.unwrap();
    // A cluster holds 16 entries, and each file takes 3
    for i in 0..6 {
        dir.create_file(&format!("another long name {i}.txt")).await.unwrap();
    }
    drop(dir);

    for crash in volume.crashes(|_| false).await {
        crash.assert_intact("LOG.BIN");
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

#[tokio::test]
async fn appending_to_a_file() {
    let volume = Volume::new().await;
    let mut file = volume.fs.root_dir().open_file("LOG.BIN").await.unwrap();
    file.seek(SeekFrom::End(0)).await.unwrap();
    file.write_all(&[0x5A; 3 * BLOCK]).await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    let before = original("LOG.BIN");
    let after = [&before[..], &[0x5A; 3 * BLOCK]].concat();
    for crash in volume.crashes(|_| false).await {
        let content = crash.content("LOG.BIN").expect("exists");
        assert!(content == before || content == after, "{}", crash.at);
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

#[tokio::test]
async fn truncating_a_file() {
    let volume = Volume::new().await;
    let mut file = volume.fs.root_dir().open_file("LOG.BIN").await.unwrap();
    file.seek(SeekFrom::Start(600)).await.unwrap();
    file.truncate().await.unwrap();
    drop(file);

    let before = original("LOG.BIN");
    for crash in volume.crashes(|_| false).await {
        let content = crash.content("LOG.BIN").expect("exists");
        assert!(content == before || content == &before[..600], "{}", crash.at);
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

#[tokio::test]
async fn removing_a_file() {
    let volume = Volume::new().await;
    volume.fs.root_dir().remove("LOG.BIN").await.unwrap();

    for crash in volume.crashes(|_| false).await {
        if crash.content("LOG.BIN").is_some() {
            crash.assert_intact("LOG.BIN");
        }
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

#[tokio::test]
async fn moving_a_file() {
    let volume = Volume::new().await;
    let root = volume.fs.root_dir();
    let other = root.open_dir("OTHER").await.unwrap();
    root.rename("LOG.BIN", &other, "renamed log.bin").await.unwrap();
    drop((root, other));

    let before = original("LOG.BIN");
    for crash in volume.crashes(is_second_entry).await {
        let found = [crash.content("LOG.BIN"), crash.content("OTHER/renamed log.bin")];
        assert!(found.iter().any(Option::is_some), "{}: lost", crash.at);
        assert!(found.into_iter().flatten().all(|c| c == before), "{}", crash.at);
        crash.assert_intact("DIR/SUB/readings from today.csv");
    }
}

#[tokio::test]
async fn moving_a_directory() {
    let volume = Volume::new().await;
    let root = volume.fs.root_dir();
    let other = root.open_dir("OTHER").await.unwrap();
    root.rename("DIR/SUB", &other, "MOVED").await.unwrap();
    drop((root, other));

    let before = original("DIR/SUB/readings from today.csv");
    for crash in volume.crashes(is_second_entry).await {
        let found = [
            crash.content("DIR/SUB/readings from today.csv"),
            crash.content("OTHER/MOVED/readings from today.csv"),
        ];
        assert!(found.iter().any(Option::is_some), "{}: lost", crash.at);
        assert!(found.into_iter().flatten().all(|c| c == before), "{}", crash.at);
        crash.assert_intact("LOG.BIN");
    }
}

/// Where the files of [`random_operations_on_several_files`] are
const SEVERAL: &[&str] = &[
    "A.BIN",
    "DIR/a file with a long name.bin",
    "DIR/SUB/c.bin",
    "OTHER/d with a long name too.bin",
];

/// What a file holds on the device and in memory. Either can be `None`, for no file.
#[derive(Clone, Default)]
struct Content {
    /// Since the last operation that saves it
    saved: Option<Vec<u8>>,
    current: Option<Vec<u8>>,
}

/// Several files that grow at the same time, are cut off, and are removed, so each gets clusters that another one had.
///
/// They have more clusters than a sector of the FAT has entries. The changes to the FAT then reach the device in several
/// steps, and a power loss between two of them must not leave an entry without its clusters, or a cluster in two files.
#[tokio::test]
async fn random_operations_on_several_files() {
    for seed in 1..=6_u64 {
        let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut below = |n: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random % n as u64) as usize
        };
        let volume = Volume::new().await;
        let mut contents = vec![Content::default(); SEVERAL.len()];
        // After each operation: what it was, how many blocks were written by then, and what the files hold
        let mut steps = Vec::new();
        {
            let root = volume.fs.root_dir();
            let mut files = [None, None, None, None];
            for step in 0..120 {
                let i = below(SEVERAL.len());
                let what = match (below(10), &mut files[i]) {
                    (0..=5, file) => {
                        if file.is_none() {
                            let opened = root.create_file(SEVERAL[i]).await.unwrap();
                            contents[i].saved.get_or_insert_with(Vec::new);
                            contents[i].current.get_or_insert_with(Vec::new);
                            *file = Some(opened);
                        }
                        let file = file.as_mut().unwrap();
                        let data = file_content(&format!("{seed} {step}"), 1 + below(12_000));
                        file.seek(SeekFrom::End(0)).await.unwrap();
                        file.write_all(&data).await.unwrap();
                        contents[i].current.as_mut().unwrap().extend(&data);
                        format!("append {} bytes to", data.len())
                    }
                    (6, Some(file)) => {
                        file.flush().await.unwrap();
                        contents[i].saved = contents[i].current.clone();
                        "flush".to_owned()
                    }
                    (7, Some(file)) => {
                        let current = contents[i].current.as_mut().unwrap();
                        let len = [0, below(current.len() + 1)][below(2)];
                        file.seek(SeekFrom::Start(len as u64)).await.unwrap();
                        file.truncate().await.unwrap();
                        current.truncate(len);
                        contents[i].saved = contents[i].current.clone();
                        format!("cut to {len} bytes")
                    }
                    (_, file) if contents[i].current.is_some() => {
                        if let Some(mut file) = file.take() {
                            file.flush().await.unwrap();
                            contents[i].saved = contents[i].current.clone();
                            steps.push((
                                format!("{step}: flush {}", SEVERAL[i]),
                                volume.writes.borrow().len(),
                                contents.clone(),
                            ));
                        }
                        root.remove(SEVERAL[i]).await.unwrap();
                        contents[i] = Content::default();
                        "remove".to_owned()
                    }
                    _ => continue,
                };
                steps.push((
                    format!("{step}: {what} {}", SEVERAL[i]),
                    volume.writes.borrow().len(),
                    contents.clone(),
                ));
            }
            for (file, content) in files.iter_mut().zip(&mut contents) {
                if let Some(file) = file {
                    file.flush().await.unwrap();
                    content.saved = content.current.clone();
                }
            }
            steps.push(("flush all".to_owned(), volume.writes.borrow().len(), contents.clone()));
        }
        volume.fs.unmount().await.unwrap();

        let writes = volume.writes.borrow();
        steps.push(("unmount".to_owned(), writes.len(), contents));
        let mut img = volume.before;
        let mut before = vec![Content::default(); SEVERAL.len()];
        let mut start = 0;
        for (what, end, after) in steps {
            for (i, (offset, block)) in writes[start..end].iter().enumerate() {
                img.write(*offset as u64, block);
                let at = format!("seed {seed}, {what}: after block {} of {}", i + 1, end - start);

                let problems = check_structure(&img);
                if !is_dirty(&img) {
                    assert_eq!(problems, [], "{at}, on a volume marked clean");
                }
                let serious: Vec<_> = problems.iter().filter(|p| !is_harmless(p)).collect();
                assert!(serious.is_empty(), "{at}: {serious:#?}");

                let (fs, _) = mount(&img).await;
                for (path, (before, after)) in SEVERAL.iter().zip(before.iter().zip(&after)) {
                    let content = read_file(&fs, path).await;
                    // A new file is empty until it is saved for the first time
                    let fine = content == before.saved || content == after.saved;
                    assert!(fine, "{at}: {path} holds something else");
                }
            }
            (start, before) = (end, after);
        }
        assert_eq!(check_structure(&img), [], "seed {seed}, in the end");
    }
}
