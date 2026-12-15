//! A disk error in any call an operation makes to the disk.
//!
//! Each test first runs an operation on a disk that works, to count its calls. It then runs it again for each of these
//! calls and each way in which the call can fail, see [`Fault`], and examines what the error leaves behind:
//!
//! * The operation reports the error, or it did everything despite it.
//! * The volume on the disk can be repaired, as after a power loss at that point. Files that the operation has nothing
//!   to do with hold what they did. A volume marked clean has no problems.
//! * If anything is left to repair in the end, the volume is still marked dirty. An error that changed nothing does not
//!   leave it so.
//! * The same mounted filesystem is still good once the disk works again. The operation can be repeated, and another
//!   file can be written, without damage to any file.
//!
//! This is done for both a card behind the adapters of `block-device-adapters`, where the disk is read and written in
//! blocks, and for a plain stream, where each field is a call of its own, and for each FAT type.

mod corpus;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fmt::{Debug, Display};
use std::rc::Rc;

use block_device_adapters::{BufStream, StreamSlice};
use embedded_fatfs::{
    Date, DateTime, Error, FatType, File, FormatVolumeOptions, FsOptions, LossyOemCpConverter, ReadWriteSeek, Time,
    TimeProvider,
};
use embedded_io_async::{Read, Seek, SeekFrom, Write};

use corpus::faulty_disk::{Call, Changes, Fault, FaultyCard, FaultyStream, Medium, BLOCK};
use corpus::formatted_fs::{file_content, MemDisk};
use corpus::verify::{check_structure, Problem};
use corpus::Fat32Image;

type FileSystem<IO> = embedded_fatfs::FileSystem<IO, Later, LossyOemCpConverter>;

/// Later than when the volume was made, so a write also changes the times in an entry
#[derive(Debug, Clone, Copy)]
struct Later;

impl TimeProvider for Later {
    fn get_current_date(&self) -> Date {
        Date::new(2030, 1, 1)
    }

    fn get_current_date_time(&self) -> DateTime {
        DateTime::new(self.get_current_date(), Time::new(12, 0, 0, 0))
    }
}

// ############################################################################################################
//                                                 LAYERS
// ############################################################################################################

/// How the filesystem gets to the disk
trait Layer {
    type Io: ReadWriteSeek;

    async fn open(medium: &Rc<RefCell<Medium>>) -> Self::Io;
}

/// A partition of a card: `StreamSlice`, `BufStream`, then a block device
struct Card;

impl Layer for Card {
    type Io = StreamSlice<BufStream<FaultyCard, BLOCK>>;

    async fn open(medium: &Rc<RefCell<Medium>>) -> Self::Io {
        let card = FaultyCard(Rc::clone(medium));
        let partition = card.partition();
        StreamSlice::new(BufStream::new(card), partition.start, partition.end)
            .await
            .unwrap()
    }
}

struct Stream;

impl Layer for Stream {
    type Io = FaultyStream;

    async fn open(medium: &Rc<RefCell<Medium>>) -> Self::Io {
        FaultyStream {
            medium: Rc::clone(medium),
            pos: 0,
        }
    }
}

async fn try_mount<L: Layer>(
    medium: &Rc<RefCell<Medium>>,
) -> Result<FileSystem<L::Io>, Error<<L::Io as embedded_io_async::ErrorType>::Error>> {
    FileSystem::new(L::open(medium).await, FsOptions::new().time_provider(Later)).await
}

// ############################################################################################################
//                                                THE VOLUME
// ############################################################################################################

const CLUSTER: usize = 512;

/// A volume, and what is on it
struct Volume {
    fat_type: FatType,
    bytes: Rc<Vec<u8>>,
    tree: Tree,
}

/// Every path, with the content of a file or `None` for a directory
type Tree = BTreeMap<String, Option<Vec<u8>>>;

const FILES: &[(&str, usize)] = &[
    ("LOG.BIN", 2000),
    ("DIR/another file.txt", 700),
    ("DIR/SUB/readings from today.csv", 1300),
];

async fn volume(fat_type: FatType) -> Volume {
    volume_with_clusters(fat_type, CLUSTER).await
}

async fn volume_with_clusters(fat_type: FatType, cluster: usize) -> Volume {
    let size = match fat_type {
        FatType::Fat12 => 2 << 20,
        FatType::Fat16 => cluster << 14,
        FatType::Fat32 => 40 << 20,
    };
    // Stale data in the free space, as on a used card
    let mut disk = MemDisk::from_bytes(vec![0x41; size]);
    let buffer = disk.buffer();
    let options = FormatVolumeOptions::new()
        .fat_type(fat_type)
        .bytes_per_cluster(cluster as u32);
    embedded_fatfs::format_volume(&mut disk, options).await.unwrap();

    let mut disk = MemDisk::clone(&disk);
    disk.seek(SeekFrom::Start(0)).await.unwrap();
    let options = FsOptions::new().time_provider(embedded_fatfs::NullTimeProvider::new());
    let fs: corpus::FileSystem = embedded_fatfs::FileSystem::new(disk, options).await.unwrap();
    assert_eq!(fs.fat_type(), fat_type);
    {
        let root = fs.root_dir();
        for dir in ["DIR", "DIR/SUB", "EMPTY", "FULL"] {
            root.create_dir(dir).await.unwrap();
        }
        for &(path, len) in FILES {
            let mut file = root.create_file(path).await.unwrap();
            file.write_all(&file_content(path, len)).await.unwrap();
            file.flush().await.unwrap();
        }
        // A cluster holds 16 entries: ".", "..", and 7 files with 2 each. The next one needs another cluster.
        for i in 0..7 {
            root.create_file(&format!("FULL/F{i}")).await.unwrap();
        }
        // Deleted entries, with stale data for the next ones to replace
        for i in 0..3 {
            let path = format!("DIR/deleted file {i}.txt");
            let mut file = root.create_file(&path).await.unwrap();
            file.write_all(&[0xDD; 600]).await.unwrap();
            file.flush().await.unwrap();
            root.remove(&path).await.unwrap();
        }
        // Computes the free cluster count, so FSInfo holds a known one
        fs.stats().await.unwrap();
    }
    let tree = read_tree(&fs).await.unwrap();
    fs.unmount().await.unwrap();

    let bytes = Rc::new(buffer.borrow().clone());
    Volume { fat_type, bytes, tree }
}

/// Reads everything on a volume.
async fn read_tree<IO: ReadWriteSeek, TP: TimeProvider>(
    fs: &embedded_fatfs::FileSystem<IO, TP, LossyOemCpConverter>,
) -> Result<Tree, Error<IO::Error>> {
    let mut tree = Tree::new();
    let mut dirs = vec![(String::new(), fs.root_dir())];
    while let Some((path, dir)) = dirs.pop() {
        let mut iter = dir.iter();
        while let Some(entry) = iter.next().await {
            let entry = entry?;
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let path = format!("{path}/{name}").trim_start_matches('/').to_owned();
            if entry.is_dir() {
                dirs.push((path.clone(), entry.to_dir()));
                tree.insert(path, None);
            } else {
                let mut content = vec![0; entry.len() as usize];
                let mut file = entry.to_file();
                let mut len = 0;
                while len < content.len() {
                    match file.read(&mut content[len..]).await? {
                        0 => return Err(Error::CorruptedFileSystem),
                        n => len += n,
                    }
                }
                tree.insert(path, Some(content));
            }
        }
    }
    Ok(tree)
}

// ############################################################################################################
//                                               OPERATIONS
// ############################################################################################################

/// Evaluates an expression again if it gave an error.
macro_rules! retry {
    ($call:expr) => {
        match $call {
            Ok(value) => Ok(value),
            Err(_) => $call,
        }
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Create,
    Overwrite,
    Append,
    /// Writes many blocks with one call, over the end of the file
    WriteLarge,
    Truncate,
    Replace,
    Remove,
    RemoveDir,
    CreateDir,
    CreateInFullDir,
    CreateDirInFullDir,
    Rename,
    Move,
    MoveIntoFullDir,
    MoveDir,
    CreateThenFlushVolume,
    /// A write where each call that fails is made again with the same `File`
    WriteAndRetry,
    /// Reads everything, where each call that fails is made again with the same `File`
    ReadAndRetry,
    ReadTree,
    Stats,
}

impl Op {
    fn is_rename(self) -> bool {
        matches!(self, Self::Rename | Self::Move | Self::MoveIntoFullDir | Self::MoveDir)
    }

    /// Whether it makes a call again that failed, so a single error is not one for the operation
    fn retries(self) -> bool {
        matches!(self, Self::WriteAndRetry | Self::ReadAndRetry)
    }

    async fn run<IO: ReadWriteSeek>(self, fs: &FileSystem<IO>) -> Result<(), Error<IO::Error>> {
        let root = fs.root_dir();
        let data = |len| file_content("written by the operation", len);
        match self {
            Self::Create => {
                let file = root.create_file("DIR/a new file.txt").await?;
                write_at(file, 0, &data(3 * CLUSTER + 100)).await
            }
            Self::Overwrite => write_at(root.open_file("LOG.BIN").await?, 300, &data(1100)).await,
            Self::Append => write_at(root.open_file("LOG.BIN").await?, 2000, &data(1100)).await,
            Self::WriteLarge => write_at(root.open_file("LOG.BIN").await?, 0, &data(20_000)).await,
            Self::Truncate => {
                let mut file = root.open_file("LOG.BIN").await?;
                file.seek(SeekFrom::Start(600)).await?;
                let result = file.truncate().await;
                close(file, result)
            }
            Self::Replace => {
                let mut file = root.open_file("LOG.BIN").await?;
                let result = file.truncate().await;
                if result.is_err() {
                    return close(file, result);
                }
                write_at(file, 0, &data(700)).await
            }
            Self::Remove => root.remove("DIR/SUB/readings from today.csv").await,
            Self::RemoveDir => root.remove("EMPTY").await,
            Self::CreateDir => root.create_dir("DIR/a new directory").await.map(drop),
            Self::CreateInFullDir => root.create_file("FULL/one more.txt").await.map(drop),
            Self::CreateDirInFullDir => root.create_dir("FULL/one more").await.map(drop),
            Self::Rename => root.rename("DIR/another file.txt", &root, "DIR/renamed file.txt").await,
            Self::Move => root.rename("DIR/another file.txt", &root, "EMPTY/moved.txt").await,
            Self::MoveIntoFullDir => root.rename("DIR/another file.txt", &root, "FULL/moved file.txt").await,
            Self::MoveDir => root.rename("DIR/SUB", &root, "EMPTY/moved").await,
            Self::CreateThenFlushVolume => {
                let file = root.create_file("NEW.TXT").await?;
                write_at(file, 0, &data(700)).await?;
                fs.flush().await
            }
            Self::WriteAndRetry => {
                let mut file = retry!(root.create_file("DIR/kept open.bin").await)?;
                let data = data(4 * CLUSTER + 100);
                let mut done = 0;
                while done < data.len() {
                    let end = data.len().min(done + 700);
                    match retry!(file.write(&data[done..end]).await) {
                        Ok(n) => done += n,
                        Err(err) => return close(file, Err(err)),
                    }
                }
                let result = retry!(file.flush().await);
                close(file, result)
            }
            Self::ReadAndRetry => {
                let mut file = retry!(root.open_file("LOG.BIN").await)?;
                let mut content = Vec::new();
                let mut buf = [0; 300];
                loop {
                    match retry!(file.read(&mut buf).await)? {
                        0 => break,
                        n => content.extend_from_slice(&buf[..n]),
                    }
                }
                assert!(content == file_content("LOG.BIN", 2000), "read something else");
                Ok(())
            }
            Self::ReadTree => read_tree(fs).await.map(drop),
            Self::Stats => fs.stats().await.map(drop),
        }
    }
}

async fn write_at<IO: ReadWriteSeek>(
    mut file: File<'_, IO, Later, LossyOemCpConverter>,
    at: u64,
    data: &[u8],
) -> Result<(), Error<IO::Error>> {
    let result = async {
        file.seek(SeekFrom::Start(at)).await?;
        file.write_all(data).await?;
        file.flush().await
    }
    .await;
    close(file, result)
}

/// Forgets the file after an error, as it can have changes that were not saved, and it panics when it is dropped with
/// those if the `dirty-file-panic` feature is on.
fn close<IO: ReadWriteSeek, E>(file: File<'_, IO, Later, LossyOemCpConverter>, result: Result<(), E>) -> Result<(), E> {
    if result.is_err() {
        std::mem::forget(file);
    }
    result
}

// ############################################################################################################
//                                                 CHECKS
// ############################################################################################################

/// Checks the disks that faults leave behind. Most faults leave the same few, so each is only checked once.
struct Checker<'a> {
    volume: &'a Volume,
    op: Op,
    /// What is on the volume when the operation is done
    after: Tree,
    image: Option<Fat32Image>,
    interrupted: HashSet<Changes>,
    finished: HashSet<Changes>,
}

/// The file that is written after a fault
const PROBE: &str = "written after the fault.bin";

impl Checker<'_> {
    /// Checks a disk as the fault left it.
    async fn check_interrupted(&mut self, changes: &Changes, what: &str) {
        if !self.interrupted.insert(changes.clone()) {
            return;
        }
        if let Some((problems, dirty)) = self.problems(changes) {
            if !dirty {
                assert_eq!(problems, [], "{what}: marked clean");
            }
            let serious: Vec<_> = problems.iter().filter(|p| !self.can_repair(p)).collect();
            assert!(serious.is_empty(), "{what}: {serious:#?}");
        }
        let tree = self.mount_and_read(changes, what).await;
        self.assert_in_between(&tree, what);
        self.check_repair(changes, &tree, what).await;
    }

    /// Checks that a repair keeps what is on a disk as the fault left it, and leaves nothing to repair.
    async fn check_repair(&mut self, changes: &Changes, before: &Tree, what: &str) {
        let medium = Medium::with_changes(&self.volume.bytes, changes.clone());
        let mut fs = try_mount::<Stream>(&medium).await.unwrap();
        let mut uses = vec![0; fs.check_buffer_size()];
        let report = fs.repair(&mut uses).await.unwrap();
        assert_eq!(report.unrepaired, 0, "{what}");
        drop(fs);

        let repaired = medium.borrow().changes().clone();
        if let Some((problems, dirty)) = self.problems(&repaired) {
            assert_eq!(problems, [], "{what}: after {report:#?}");
            assert!(!dirty, "{what}: still marked dirty after the repair");
        }
        let after = self.mount_and_read(&repaired, what).await;
        let lost: Vec<_> = before.iter().filter(|&(path, c)| after.get(path) != Some(c)).collect();
        // Of the two entries that a rename leaves, one goes, with the paths of everything in it
        assert!(
            lost.is_empty() || (self.op.is_rename() && report.removed_entries == 1),
            "{what}: the repair lost {:?}",
            lost.iter().map(|(path, _)| path).collect::<Vec<_>>()
        );
        let names = |tree: &Tree| tree.values().flatten().cloned().collect::<HashSet<_>>();
        assert!(names(before) == names(&after), "{what}: the repair lost a file");
    }

    /// Checks that a rename that failed left one entry, not two that share their clusters. Removing either of those, as a
    /// caller may do after an error, would free the clusters of both.
    fn check_one_entry(&mut self, changes: &Changes, what: &str) {
        if let Some((problems, _)) = self.problems(changes) {
            let shared: Vec<_> = problems
                .iter()
                .filter(|p| matches!(p, Problem::CrossLinked { .. } | Problem::WrongDotEntry { .. }))
                .collect();
            assert!(shared.is_empty(), "{what}: after the error: {shared:#?}");
        }
    }

    /// Checks a disk after it was unmounted, some time after the fault.
    async fn check_finished(&mut self, changes: &Changes, what: &str) {
        if !self.finished.insert(changes.clone()) {
            return;
        }
        if let Some((problems, dirty)) = self.problems(changes) {
            // Nobody looks for what is left to repair on a volume marked clean
            if !dirty {
                assert_eq!(problems, [], "{what}: marked clean in the end");
            }
            let serious: Vec<_> = problems
                .iter()
                .filter(|p| !self.can_repair(p) || matches!(p, Problem::FsInfoFreeCount { .. }))
                .collect();
            assert!(serious.is_empty(), "{what}: {serious:#?}");
        }
        let mut tree = self.mount_and_read(changes, what).await;
        self.assert_finished(&mut tree, what);
    }

    /// What is wrong with the volume, and whether it is marked dirty. Only for FAT32, which is what the checker knows.
    fn problems(&mut self, changes: &Changes) -> Option<(Vec<Problem>, bool)> {
        let image = self.image.as_mut()?;
        for (block, bytes) in changes {
            image.write((block * BLOCK) as u64, bytes);
        }
        let problems = check_structure(image);
        let dirty = image.read(0x41, 1)[0] & 1 != 0;
        for block in changes.keys() {
            let original = &self.volume.bytes[block * BLOCK..][..BLOCK];
            image.write((block * BLOCK) as u64, original);
        }
        Some((problems, dirty))
    }

    async fn mount_and_read(&self, changes: &Changes, what: &str) -> Tree {
        let medium = Medium::with_changes(&self.volume.bytes, changes.clone());
        let fs = try_mount::<Stream>(&medium).await;
        let fs = fs.unwrap_or_else(|err| panic!("{what}: mount: {err:?}"));
        let tree = read_tree(&fs).await;
        tree.unwrap_or_else(|err| panic!("{what}: read: {err:?}"))
    }

    /// Whether a disk check repairs `problem` without any loss.
    fn can_repair(&self, problem: &Problem) -> bool {
        match problem {
            Problem::LostCluster { .. }
            | Problem::ChainExceedsSize { .. }
            | Problem::OrphanLfn { .. }
            | Problem::FatMirrorMismatch { .. }
            | Problem::FsInfoFreeCount { .. } => true,
            // Between its two steps, a rename leaves two entries for one file or directory
            Problem::CrossLinked { .. } | Problem::SizeExceedsChain { .. } | Problem::WrongDotEntry { .. } => {
                self.op.is_rename()
            }
            _ => false,
        }
    }

    /// Asserts that each file is as it was before the operation, or after it, or part of the way there.
    fn assert_in_between(&self, tree: &Tree, what: &str) {
        let before = &self.volume.tree;
        let after = &self.after;
        for path in tree.keys().chain(before.keys()).chain(after.keys()) {
            let (was, is, will_be) = (before.get(path), tree.get(path), after.get(path));
            let fine = match (was, is, will_be) {
                _ if is == was || is == will_be => true,
                _ if self.op.is_rename() => false,
                // Being created or replaced, from the start on
                (None | Some(Some(_)), Some(Some(is)), Some(Some(will_be))) => {
                    let was = was.and_then(Option::as_deref).unwrap_or_default();
                    is.len() <= was.len().max(will_be.len())
                        && (0..is.len()).all(|i| [was.get(i), will_be.get(i)].contains(&Some(&is[i])))
                }
                _ => false,
            };
            assert!(
                fine,
                "{what}: {path:?} is {}, was {}, will be {}",
                describe(is),
                describe(was),
                describe(will_be)
            );
        }
        if self.op.is_rename() {
            let holds = |state: &Tree| state.iter().all(|(path, content)| tree.get(path) == Some(content));
            assert!(holds(before) || holds(after), "{what}: in neither place");
        }
    }

    /// Asserts that the operation is done, and [`PROBE`] is written.
    fn assert_finished(&self, tree: &mut Tree, what: &str) {
        assert!(tree.remove(PROBE) == Some(Some(probe_content())), "{what}: {PROBE}");
        for path in tree.keys().chain(self.after.keys()) {
            let (is, should_be) = (tree.get(path), self.after.get(path));
            assert!(
                is == should_be,
                "{what}: in the end {path:?} is {}, not {}",
                describe(is),
                describe(should_be)
            );
        }
    }
}

fn describe(node: Option<&Option<Vec<u8>>>) -> String {
    match node {
        None => "not there".to_owned(),
        Some(None) => "a directory".to_owned(),
        Some(Some(content)) => format!("{} bytes, {:02X?}...", content.len(), &content[..content.len().min(8)]),
    }
}

fn probe_content() -> Vec<u8> {
    file_content(PROBE, 5 * CLUSTER + 10)
}

/// Whether the flag is set that tells a disk check to look at the volume.
fn is_marked_dirty(volume: &Volume, changes: &Changes) -> bool {
    let boot_sector = changes.get(&0).map_or(&volume.bytes[..BLOCK], |block| &block[..]);
    boot_sector[flags_offset(volume.fat_type)] & 1 != 0
}

fn flags_offset(fat_type: FatType) -> usize {
    match fat_type {
        FatType::Fat32 => 0x41,
        FatType::Fat12 | FatType::Fat16 => 0x25,
    }
}

/// Whether `err` came from the disk, and is not something made up in response.
fn is_io<E>(err: &Error<E>) -> bool {
    matches!(err, Error::Io(_))
}

async fn fail_every_call<L: Layer>(volume: &Volume, op: Op)
where
    <L::Io as embedded_io_async::ErrorType>::Error: Debug + Display,
{
    // Without a fault
    let medium = Medium::new(&volume.bytes);
    let fs = try_mount::<L>(&medium).await.unwrap();
    medium.borrow_mut().forget_calls();
    op.run(&fs).await.unwrap();
    let calls = medium.borrow().calls().to_vec();
    fs.flush().await.unwrap();
    assert_eq!(
        is_marked_dirty(volume, medium.borrow().changes()),
        is_marked_dirty(volume, &Changes::new()),
        "{op:?} without a fault"
    );
    let mut checker = Checker {
        volume,
        op,
        after: read_tree(&fs).await.unwrap(),
        image: (volume.fat_type == FatType::Fat32).then(|| Fat32Image::parse(volume.bytes.to_vec())),
        interrupted: HashSet::new(),
        finished: HashSet::new(),
    };
    drop(fs);

    for (n, call) in calls.iter().enumerate() {
        for &fault in call.faults() {
            for next in [Next::Repeat, Next::WriteProbe] {
                let what = format!(
                    "{:?}, {op:?}, {fault:?} in call {n} of {}, a {call:?}, then {next:?}",
                    volume.fat_type,
                    calls.len()
                );
                fail_call::<L>(&mut checker, n, fault, next, &what).await;
            }
        }
    }
    println!(
        "{:?} {op:?}: {} calls, {} + {} different disks",
        volume.fat_type,
        calls.len(),
        checker.interrupted.len(),
        checker.finished.len()
    );
}

/// What happens first once the disk works again
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// The operation is repeated
    Repeat,
    /// [`PROBE`] is written
    WriteProbe,
}

async fn fail_call<L: Layer>(checker: &mut Checker<'_>, n: usize, fault: Fault, next: Next, what: &str)
where
    <L::Io as embedded_io_async::ErrorType>::Error: Debug + Display,
{
    let op = checker.op;
    let medium = Medium::new(&checker.volume.bytes);
    let fs = try_mount::<L>(&medium).await.unwrap();

    medium.borrow_mut().fail_call(n, fault);
    let result = op.run(&fs).await;
    assert!(medium.borrow().calls().len() > n, "{what}: not reached");
    medium.borrow_mut().reconnect();
    match &result {
        Ok(()) => assert!(fault != Fault::Gone, "{what}: the error is not reported"),
        Err(err) => {
            assert!(is_io(err), "{what}: reported as {err:?}");
            assert!(!op.retries() || fault == Fault::Gone, "{what}: failed twice");
        }
    }
    let changes = medium.borrow().changes().clone();
    checker.check_interrupted(&changes, what).await;
    if op.is_rename() && fault != Fault::Gone {
        fs.flush().await.unwrap();
        let changes = medium.borrow().changes().clone();
        checker.check_one_entry(&changes, what);
    }

    if next == Next::WriteProbe {
        write_probe(&fs, checker.volume, &medium, what).await;
    }
    // The disk works again, so the operation does too, unless it was done already
    if result.is_err() {
        match op.run(&fs).await {
            Ok(()) => {}
            Err(Error::NotFound) if matches!(op, Op::Remove | Op::RemoveDir) || op.is_rename() => {}
            Err(err) => panic!("{what}: failed again with {err:?}"),
        }
    }
    if next == Next::Repeat {
        write_probe(&fs, checker.volume, &medium, what).await;
    }

    let mut tree = read_tree(&fs)
        .await
        .unwrap_or_else(|err| panic!("{what}: read after it: {err:?}"));
    checker.assert_finished(&mut tree, what);
    fs.unmount().await.unwrap();
    let changes = medium.borrow().changes().clone();
    checker.check_finished(&changes, what).await;
    if matches!(op, Op::ReadAndRetry | Op::ReadTree) {
        let dirty = is_marked_dirty(checker.volume, &changes);
        assert!(!dirty, "{what}: marked dirty for an error that changed nothing");
    }
}

async fn write_probe<IO: ReadWriteSeek>(
    fs: &FileSystem<IO>,
    volume: &Volume,
    medium: &Rc<RefCell<Medium>>,
    what: &str,
) {
    let written = async {
        let file = fs.root_dir().create_file(PROBE).await?;
        write_at(file, 0, &probe_content()).await
    }
    .await;
    written.unwrap_or_else(|err| panic!("{what}: write after it: {err:?}"));
    assert!(
        is_marked_dirty(volume, medium.borrow().changes()),
        "{what}: marked clean while it is changed"
    );
}

macro_rules! fault_tests {
    ($($name:ident: $op:ident,)*) => {$(
        mod $name {
            use super::*;

            #[tokio::test]
            async fn on_a_card() {
                for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
                    fail_every_call::<Card>(&volume(fat_type).await, Op::$op).await;
                }
            }

            #[tokio::test]
            async fn on_a_stream() {
                for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
                    fail_every_call::<Stream>(&volume(fat_type).await, Op::$op).await;
                }
            }
        }
    )*};
}

fault_tests! {
    create: Create,
    overwrite: Overwrite,
    append: Append,
    truncate: Truncate,
    replace: Replace,
    remove: Remove,
    remove_dir: RemoveDir,
    create_dir: CreateDir,
    create_in_full_dir: CreateInFullDir,
    create_dir_in_full_dir: CreateDirInFullDir,
    rename: Rename,
    move_file: Move,
    move_into_full_dir: MoveIntoFullDir,
    move_dir: MoveDir,
    create_then_flush_volume: CreateThenFlushVolume,
    write_and_retry: WriteAndRetry,
    read_and_retry: ReadAndRetry,
    read_everything: ReadTree,
}

/// Runs random operations on one mounted filesystem, where most of them meet an error, and some of them several.
///
/// Each is repeated until it works. The same operations on a disk that always works must give the same files.
async fn fail_at_random<L: Layer>(volume: &Volume, seeds: std::ops::Range<u64>, max_calls: usize)
where
    <L::Io as embedded_io_async::ErrorType>::Error: Debug + Display,
{
    // Not `Append`: its end depends on how long the file is, so repeating it can give a longer file
    const OPS: &[Op] = &[
        Op::Create,
        Op::Overwrite,
        Op::Truncate,
        Op::Replace,
        Op::Remove,
        Op::RemoveDir,
        Op::CreateDir,
        Op::CreateInFullDir,
        Op::CreateDirInFullDir,
        Op::Rename,
        Op::Move,
        Op::MoveIntoFullDir,
        Op::MoveDir,
        Op::CreateThenFlushVolume,
        Op::ReadTree,
        Op::Stats,
    ];
    for seed in seeds {
        let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut below = |n: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random % n as u64) as usize
        };
        let medium = Medium::new(&volume.bytes);
        let mut fs = try_mount::<L>(&medium).await.unwrap();
        let good_medium = Medium::new(&volume.bytes);
        let good_fs = try_mount::<L>(&good_medium).await.unwrap();

        for step in 0..30 {
            let op = OPS[below(OPS.len())];
            let expected = op.run(&good_fs).await;
            let mut what = format!("{:?}, seed {seed}, step {step}, {op:?}", volume.fat_type);

            let mut result = Ok(());
            for attempt in 0..4 {
                if attempt < 3 {
                    let fault = [Fault::Nothing, Fault::Half, Fault::Everything, Fault::Gone][below(4)];
                    let n = below(max_calls);
                    medium.borrow_mut().fail_call(n, fault);
                    what += &format!(", {fault:?} in call {n}");
                }
                result = op.run(&fs).await;
                medium.borrow_mut().reconnect();
                if !matches!(result, Err(Error::Io(_))) {
                    break;
                }
            }
            let same = format!("{result:?}") == format!("{expected:?}");
            // An attempt that failed can have done it all the same
            let done_before = expected.is_ok() && matches!(result, Err(Error::NotFound));
            assert!(same || done_before, "{what}: {result:?}, not {expected:?}");

            let tree = read_tree(&fs).await.unwrap_or_else(|err| panic!("{what}: {err:?}"));
            let good_tree = read_tree(&good_fs).await.unwrap();
            for path in tree.keys().chain(good_tree.keys()) {
                let (is, should_be) = (tree.get(path), good_tree.get(path));
                assert!(
                    is == should_be,
                    "{what}: {path:?} is {}, not {}",
                    describe(is),
                    describe(should_be)
                );
            }

            if below(8) == 0 {
                fs.unmount().await.unwrap();
                if volume.fat_type == FatType::Fat32 {
                    let mut image = Fat32Image::parse(volume.bytes.to_vec());
                    for (block, bytes) in medium.borrow().changes() {
                        image.write((block * BLOCK) as u64, bytes);
                    }
                    let mut problems = check_structure(&image);
                    let dirty = is_marked_dirty(volume, medium.borrow().changes());
                    // Mounting a volume marked dirty ignores the free cluster count
                    problems.retain(|problem| {
                        !dirty
                            || !matches!(
                                problem,
                                Problem::LostCluster { .. }
                                    | Problem::ChainExceedsSize { .. }
                                    | Problem::OrphanLfn { .. }
                                    | Problem::FatMirrorMismatch { .. }
                                    | Problem::FsInfoFreeCount { .. }
                            )
                    });
                    assert_eq!(problems, [], "{what}");
                }
                fs = try_mount::<L>(&medium).await.unwrap();
            }
        }
    }
}

#[tokio::test]
async fn random_faults_on_a_card() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        fail_at_random::<Card>(&volume(fat_type).await, 1..seeds(60), 40).await;
    }
}

#[tokio::test]
async fn random_faults_on_a_stream() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        fail_at_random::<Stream>(&volume(fat_type).await, 1..seeds(20), 900).await;
    }
}

/// How many seeds to try, which the environment can change for a longer run
fn seeds(default: u64) -> u64 {
    std::env::var("EMBEDDED_FATFS_FAULT_SEEDS").map_or(default, |n| n.parse().unwrap())
}

/// Mounts a volume, where each call can fail.
async fn fail_mount<L: Layer>(volume: &Volume)
where
    <L::Io as embedded_io_async::ErrorType>::Error: Debug + Display,
{
    let medium = Medium::new(&volume.bytes);
    drop(try_mount::<L>(&medium).await.unwrap());
    let calls = medium.borrow().calls().to_vec();
    for (n, call) in calls.iter().enumerate() {
        for &fault in call.faults() {
            let what = format!("{:?}, mount, {fault:?} in call {n}, a {call:?}", volume.fat_type);
            let medium = Medium::new(&volume.bytes);
            medium.borrow_mut().fail_call(n, fault);
            match try_mount::<L>(&medium).await {
                Ok(_) => panic!("{what}: the error is not reported"),
                Err(err) => assert!(is_io(&err), "{what}: reported as {err:?}"),
            }
            assert!(medium.borrow().changes().is_empty(), "{what}: changed the disk");
            medium.borrow_mut().reconnect();
            try_mount::<L>(&medium).await.unwrap();
        }
    }
}

/// Formats a disk that holds another volume, where each call can fail.
///
/// A disk that was only formatted in part must not pass for a volume, as what it holds in place of the FAT and the root
/// directory is what was there before.
async fn fail_format<L: Layer>(volume: &Volume)
where
    <L::Io as embedded_io_async::ErrorType>::Error: Debug + Display,
{
    async fn format<L: Layer>(
        medium: &Rc<RefCell<Medium>>,
        fat_type: FatType,
    ) -> Result<(), Error<<L::Io as embedded_io_async::ErrorType>::Error>> {
        // With one FAT instead of two, everything after it moves
        let options = FormatVolumeOptions::new()
            .fat_type(fat_type)
            .bytes_per_cluster(CLUSTER as u32)
            .fats(1)
            .volume_label(*b"FORMATTED  ");
        embedded_fatfs::format_volume(&mut L::open(medium).await, options).await
    }

    let medium = Medium::new(&volume.bytes);
    format::<L>(&medium, volume.fat_type).await.unwrap();
    let calls = medium.borrow().calls().to_vec();
    let formatted = medium.borrow().changes().clone();

    let mut checked = HashSet::new();
    for (n, call) in calls.iter().enumerate() {
        for &fault in call.faults() {
            let what = format!(
                "{:?}, format, {fault:?} in call {n} of {}, a {call:?}",
                volume.fat_type,
                calls.len()
            );
            let medium = Medium::new(&volume.bytes);
            medium.borrow_mut().fail_call(n, fault);
            let err = format::<L>(&medium, volume.fat_type).await.expect_err(&what);
            assert!(is_io(&err), "{what}: reported as {err:?}");
            medium.borrow_mut().reconnect();

            let changes = medium.borrow().changes().clone();
            if changes != formatted && !changes.is_empty() && checked.insert(changes) {
                if let Ok(fs) = try_mount::<Stream>(&medium).await {
                    let tree = read_tree(&fs).await;
                    panic!("{what}: passes for a volume that holds {tree:?}");
                }
            }

            format::<L>(&medium, volume.fat_type).await.unwrap();
            assert!(*medium.borrow().changes() == formatted, "{what}: formatted differently");
        }
    }
}

#[tokio::test]
async fn mount() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        let volume = volume(fat_type).await;
        fail_mount::<Card>(&volume).await;
        fail_mount::<Stream>(&volume).await;
    }
}

#[tokio::test]
async fn format_on_a_card() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        fail_format::<Card>(&volume(fat_type).await).await;
    }
}

#[tokio::test]
async fn format_on_a_stream() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        fail_format::<Stream>(&volume(fat_type).await).await;
    }
}

/// With 512 bytes a cluster, the card never gets more than one block at a time.
#[tokio::test]
async fn several_blocks_at_once_on_a_card() {
    for fat_type in [FatType::Fat12, FatType::Fat16] {
        let volume = volume_with_clusters(fat_type, 4 * BLOCK).await;

        let medium = Medium::new(&volume.bytes);
        let fs = try_mount::<Card>(&medium).await.unwrap();
        medium.borrow_mut().forget_calls();
        Op::WriteLarge.run(&fs).await.unwrap();
        let is_several = |call: &Call| matches!(call, Call::Write(len) if *len > BLOCK);
        assert!(medium.borrow().calls().iter().any(is_several));
        drop(fs);

        for op in [Op::WriteLarge, Op::Create, Op::Replace, Op::WriteAndRetry, Op::ReadTree] {
            fail_every_call::<Card>(&volume, op).await;
        }
    }
}

/// Only on a card: on a stream, each entry in the FAT is a call, all the same.
#[tokio::test]
async fn stats_on_a_card() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        let mut volume = volume(fat_type).await;
        // Marked dirty, so the clusters are counted on FAT32 too
        Rc::get_mut(&mut volume.bytes).unwrap()[flags_offset(fat_type)] |= 1;
        fail_every_call::<Card>(&volume, Op::Stats).await;
    }
}
