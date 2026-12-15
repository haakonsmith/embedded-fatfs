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
