//! Random operations, compared with a model of a filesystem that is too simple to be wrong.
//!
//! Each run makes the same calls on a volume and on a [`Model`], and both must give the same result. The volume must
//! hold what the model does, also after it is mounted again, and lose no clusters. A failed assertion gives the seed
//! and the step, and the same seed always does the same operations.

mod corpus;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::rc::Rc;

use embedded_fatfs::{Error, FatType, FormatVolumeOptions, FsOptions, NullTimeProvider};
use embedded_io_async::{ErrorKind, Read, Seek, SeekFrom, Write};

use corpus::formatted_fs::MemDisk;
use corpus::{verify, Fat32Image, FileSystem};

const SEEDS: u64 = 12;
const STEPS: usize = 250;
const CLUSTER: usize = 512;

/// Few enough that operations often meet an existing name. With and without long name entries, and not in ASCII.
const NAMES: &[&str] = &[
    "A.TXT",
    "readings.csv",
    "a much longer name, of 3 entries.txt",
    "été",
    "DIR",
    "sub directory",
];

enum Node {
    File(Vec<u8>),
    Dir,
}

/// Every file and directory by path, except the root
#[derive(Default)]
struct Model(BTreeMap<String, Node>);

impl Model {
    /// Each directory, with the root as an empty path
    fn dirs(&self) -> Vec<String> {
        let dirs = self.0.iter().filter(|(_, node)| matches!(node, Node::Dir));
        std::iter::once(String::new())
            .chain(dirs.map(|(path, _)| path.clone()))
            .collect()
    }

    fn names_in(&self, dir: &str) -> Vec<String> {
        let mut names: Vec<_> = self
            .0
            .keys()
            .filter_map(|path| {
                let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
                (parent == dir).then(|| name.to_owned())
            })
            .collect();
        names.sort();
        names
    }

    fn remove(&mut self, path: &str) -> Result<(), Error<ErrorKind>> {
        match self.0.get(path) {
            None => Err(Error::NotFound),
            Some(Node::Dir) if !self.names_in(path).is_empty() => Err(Error::DirectoryIsNotEmpty),
            Some(_) => {
                self.0.remove(path);
                Ok(())
            }
        }
    }

    fn create_dir(&mut self, path: &str) -> Result<(), Error<ErrorKind>> {
        match self.0.get(path) {
            Some(Node::File(_)) => Err(Error::InvalidInput),
            Some(Node::Dir) => Ok(()),
            None => {
                self.0.insert(path.to_owned(), Node::Dir);
                Ok(())
            }
        }
    }

    fn rename(&mut self, src: &str, dst: &str) -> Result<(), Error<ErrorKind>> {
        let inside = format!("{src}/");
        if !self.0.contains_key(src) {
            Err(Error::NotFound)
        } else if src == dst {
            Ok(())
        } else if self.0.contains_key(dst) {
            Err(Error::AlreadyExists)
        } else if dst.starts_with(&inside) {
            Err(Error::InvalidInput)
        } else {
            let moved: Vec<_> = self
                .0
                .keys()
                .filter(|path| *path == src || path.starts_with(&inside))
                .cloned()
                .collect();
            for path in moved {
                let node = self.0.remove(&path).unwrap();
                self.0.insert(format!("{dst}{}", &path[src.len()..]), node);
            }
            Ok(())
        }
    }
}

/// A xorshift generator
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.below(256) as u8).collect()
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

async fn mount(buffer: &Rc<RefCell<Vec<u8>>>, disk: &MemDisk) -> FileSystem {
    let mut disk = disk.clone();
    disk.seek(SeekFrom::Start(0)).await.unwrap();
    assert!(Rc::ptr_eq(buffer, &disk.buffer()));
    let options = FsOptions::new().time_provider(NullTimeProvider::new());
    FileSystem::new(disk, options).await.unwrap()
}

async fn open_dir<'a>(
    fs: &'a FileSystem,
    path: &str,
) -> embedded_fatfs::Dir<'a, MemDisk, NullTimeProvider, embedded_fatfs::LossyOemCpConverter> {
    if path.is_empty() {
        fs.root_dir()
    } else {
        fs.root_dir().open_dir(path).await.unwrap()
    }
}

fn assert_same<T, U: Debug>(volume: Result<T, Error<ErrorKind>>, model: Result<U, Error<ErrorKind>>, what: &str) {
    let volume = format!("{:?}", volume.map(drop));
    let model = format!("{:?}", model.map(drop));
    assert_eq!(volume, model, "{what}");
}

/// One operation, on both the volume and the model
async fn step(fs: &FileSystem, model: &mut Model, rng: &mut Rng, what: &str) {
    let root = fs.root_dir();
    let dirs = model.dirs();
    let path = join(rng.pick(&dirs), rng.pick(NAMES));

    match rng.below(10) {
        0..=3 => {
            let what = format!("{what}: write {path}");
            let mut file = match root.create_file(&path).await {
                Ok(file) => file,
                Err(err) => {
                    assert!(matches!(err, Error::InvalidInput), "{what}: {err:?}");
                    assert!(matches!(model.0.get(&path), Some(Node::Dir)), "{what}");
                    return;
                }
            };
            let Node::File(content) = model.0.entry(path).or_insert(Node::File(Vec::new())) else {
                panic!("{what}: opened a directory");
            };
            // Often at or next to the end of a cluster
            let mut at = rng.below(content.len() + 1);
            if rng.below(2) == 0 {
                at -= at % CLUSTER;
            }
            let len = [
                0,
                1,
                CLUSTER - 1,
                CLUSTER,
                CLUSTER + 1,
                3 * CLUSTER,
                rng.below(5 * CLUSTER),
            ][rng.below(7)];
            let data = rng.bytes(len);
            file.seek(SeekFrom::Start(at as u64)).await.unwrap();
            file.write_all(&data).await.unwrap();
            file.flush().await.unwrap();

            content.resize(content.len().max(at + len), 0);
            content[at..at + len].copy_from_slice(&data);
        }
        4 => {
            if let Some(Node::File(content)) = model.0.get_mut(&path) {
                let at = rng.below(content.len() + 1);
                let mut file = root.open_file(&path).await.unwrap();
                file.seek(SeekFrom::Start(at as u64)).await.unwrap();
                file.truncate().await.unwrap();
                file.flush().await.unwrap();
                content.truncate(at);
            }
        }
        5 => {
            let expected = model.create_dir(&path);
            let what = format!("{what}: create_dir {path}");
            assert_same(root.create_dir(&path).await, expected, &what);
        }
        6 | 7 => {
            let expected = model.remove(&path);
            let what = format!("{what}: remove {path}");
            assert_same(root.remove(&path).await, expected, &what);
        }
        _ => {
            // Either end of the rename can be given from any directory above it
            let dst_parent = rng.pick(&dirs);
            let dst = join(dst_parent, rng.pick(NAMES));
            let above: Vec<_> = dirs
                .iter()
                .filter(|dir| dir.is_empty() || dst.starts_with(&format!("{dir}/")))
                .collect();
            let from = *rng.pick(&above);
            let dst_from = dst[from.len()..].trim_start_matches('/');

            let expected = model.rename(&path, &dst);
            let what = format!("{what}: rename {path} to {dst}, as {dst_from} from {from:?}");
            let dst_dir = open_dir(fs, from).await;
            assert_same(root.rename(&path, &dst_dir, dst_from).await, expected, &what);
        }
    }
}

async fn assert_volume_is(fs: &FileSystem, model: &Model, what: &str) {
    for dir in model.dirs() {
        let mut names = corpus::ls(fs, &dir).await;
        names.retain(|name| name != "." && name != "..");
        assert_eq!(names, model.names_in(&dir), "{what}: names in {dir:?}");
    }
    for (path, node) in &model.0 {
        let Node::File(expected) = node else { continue };
        let mut file = fs.root_dir().open_file(path).await.unwrap();
        assert_eq!(file.size(), Some(expected.len() as u32), "{what}: size of {path}");
        let mut content = vec![0; expected.len()];
        file.read_exact(&mut content).await.unwrap();
        assert!(content == *expected, "{what}: content of {path}");
        assert_eq!(file.read(&mut [0]).await.unwrap(), 0, "{what}: {path} goes on");
    }
}

async fn run(fat_type: FatType, size: usize) {
    for seed in 1..=SEEDS {
        let mut rng = Rng::new(seed);
        let mut model = Model::default();

        // Stale data in the free space, as on a used card
        let mut disk = MemDisk::from_bytes(vec![0x41; size]);
        let buffer = disk.buffer();
        let options = FormatVolumeOptions::new()
            .fat_type(fat_type)
            .bytes_per_cluster(CLUSTER as u32)
            .volume_label(*b"MODEL      ");
        embedded_fatfs::format_volume(&mut disk, options).await.unwrap();
        let mut fs = mount(&buffer, &disk).await;
        assert_eq!(fs.fat_type(), fat_type);
        let free = fs.stats().await.unwrap().free_clusters();

        for i in 0..STEPS {
            let what = format!("{fat_type:?}, seed {seed}, step {i}");
            step(&fs, &mut model, &mut rng, &what).await;
            if i % 50 == 49 {
                assert_volume_is(&fs, &model, &what).await;
                let mut buffer_for_check = vec![0; fs.check_buffer_size()];
                let found = fs.check(&mut buffer_for_check).await.unwrap();
                assert!(found.is_clean(), "{what}: {found:#?}");
                fs.unmount().await.unwrap();
                if fat_type == FatType::Fat32 {
                    let img = Fat32Image::parse(buffer.borrow().clone());
                    assert_eq!(verify::check(&img), [], "{what}");
                }
                fs = mount(&buffer, &disk).await;
                assert_volume_is(&fs, &model, &what).await;
            }
        }

        // With everything removed, deepest first, every cluster is free again. The root directory of a FAT32 volume is
        // itself a chain, which never shrinks, but `verify::check` finds lost clusters there.
        let paths: Vec<_> = model.0.keys().rev().cloned().collect();
        for path in paths {
            fs.root_dir().remove(&path).await.unwrap();
        }
        fs.unmount().await.unwrap();
        if fat_type != FatType::Fat32 {
            let stats = mount(&buffer, &disk).await.stats().await.unwrap();
            assert_eq!(stats.free_clusters(), free, "{fat_type:?}, seed {seed}: lost clusters");
        }
    }
}

#[tokio::test]
async fn fat12_behaves_like_the_model() {
    run(FatType::Fat12, 2 * 1024 * 1024).await;
}

#[tokio::test]
async fn fat16_behaves_like_the_model() {
    run(FatType::Fat16, 8 * 1024 * 1024).await;
}

#[tokio::test]
async fn fat32_behaves_like_the_model() {
    run(FatType::Fat32, 40 * 1024 * 1024).await;
}
