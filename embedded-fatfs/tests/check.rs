//! Checking and repairing a damaged volume.
//!
//! Each test damages a known-good volume in one way, and [`corpus::repair`] then holds the result against the reference
//! checker of the tests, which shares nothing with the code under test.

mod corpus;

use std::collections::BTreeMap;
use std::rc::Rc;

use block_device_adapters::{BufStream, StreamSlice};
use corpus::faulty_disk::{Call, Changes, Fault, FaultyCard, Medium, BLOCK};
use corpus::formatted_fs::{build, file_content, MemDisk, FILES};
use corpus::image::{dirent, FAT_BAD, FAT_EOC, FAT_FREE};
use corpus::verify::check_structure;
use corpus::{mark_dirty, mount, repair, Fat32Image};
use embedded_fatfs::{
    CheckReport, Dir, Error, FatType, FileSystem, FormatVolumeOptions, FsOptions, LossyOemCpConverter,
    NullTimeProvider, ReadWriteSeek,
};
use embedded_io_async::{Read, Write};

/// Every path, with the content of a file or `None` for a directory
type Tree = BTreeMap<String, Option<Vec<u8>>>;

async fn read_tree(img: &Fat32Image) -> Tree {
    let (fs, _) = mount(img).await;
    let mut tree = Tree::new();
    Box::pin(read_dir(fs.root_dir(), "", &mut tree)).await;
    tree
}

async fn read_dir<IO: ReadWriteSeek>(
    dir: Dir<'_, IO, NullTimeProvider, LossyOemCpConverter>,
    path: &str,
    tree: &mut Tree,
) {
    for entry in dir.iter().collect().await {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let path = format!("{path}{name}");
        if entry.is_dir() {
            Box::pin(read_dir(entry.to_dir(), &format!("{path}/"), tree)).await;
            tree.insert(path, None);
        } else {
            let mut content = vec![0; entry.len() as usize];
            entry.to_file().read_exact(&mut content).await.unwrap();
            tree.insert(path, Some(content));
        }
    }
}

fn pristine_tree() -> Tree {
    let files = FILES
        .iter()
        .map(|&(path, len)| (path.to_string(), Some(file_content(path, len))));
    let dirs = ["DATA", "DATA/SUB"].map(|path| (path.to_string(), None));
    files.chain(dirs).collect()
}

/// Repairs `img`, which must leave `expected` on the volume.
async fn assert_repaired(img: &Fat32Image, expected: &Tree) -> CheckReport {
    let (repaired, report) = repair(img).await;
    let tree = read_tree(&repaired).await;
    let names = |tree: &Tree| tree.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&tree), names(expected));
    for (path, content) in &tree {
        assert!(*content == expected[path], "{path} changed");
    }
    report
}

/// What the report must say, where `set` says what is wrong
fn report(files: u32, directories: u32, set: impl FnOnce(&mut CheckReport)) -> CheckReport {
    let mut report = CheckReport::default();
    report.files = files;
    report.directories = directories;
    set(&mut report);
    report
}

struct Volume {
    img: Fat32Image,
    tree: Tree,
    root: u32,
    data: u32,
}

impl Volume {
    async fn new() -> Self {
        let img = build().await;
        assert_eq!(check_structure(&img), []);
        let root = img.geom().root_cluster;
        let data = img.dir_cluster("DATA");
        Self {
            tree: pristine_tree(),
            img,
            root,
            data,
        }
    }

    /// The clusters of the file or directory with this short name in the root directory
    fn chain(&self, name: &str) -> Vec<u32> {
        self.img
            .chain(self.img.entry_first_cluster(self.img.sfn(self.root, name)))
    }

    /// A free cluster, filled with `content`
    fn free_cluster(&mut self, content: &[u8]) -> u32 {
        let cluster = self.img.free_clusters(2, 1)[0];
        let size = self.img.geom().bytes_per_cluster() as usize;
        let content: Vec<u8> = content.iter().copied().cycle().take(size).collect();
        let offset = self.img.geom().cluster_offset(cluster);
        self.img.write(offset, &content);
        cluster
    }

    fn shorten(&mut self, path: &str, len: usize) {
        self.tree
            .get_mut(path)
            .and_then(Option::as_mut)
            .expect("a file")
            .truncate(len);
    }
}

#[tokio::test]
async fn a_good_volume_is_not_written_to() {
    let volume = Volume::new().await;
    let (mut fs, buffer) = mount(&volume.img).await;
    let mut uses = vec![0; fs.check_buffer_size()];
    let found = fs.repair(&mut uses).await.unwrap();
    assert!(found.is_clean());
    assert_eq!(found, report(6, 2, |_| ()));
    assert!(*buffer.borrow() == volume.img.as_bytes());
}

/// What is not on the disk yet is not damage: here the first block of the FAT, which is the first to be compared with the
/// second copy.
#[tokio::test]
async fn a_check_sees_what_is_not_written_yet() {
    let mut fs = mount_card(&Medium::new(&card(FatType::Fat12).await)).await;
    let mut file = fs.root_dir().create_file("UNSAVED.BIN").await.unwrap();
    file.write_all(&file_content("UNSAVED.BIN", 3000)).await.unwrap();
    // Dropping it would panic, as it is not flushed
    std::mem::forget(file);

    let mut uses = vec![0; fs.check_buffer_size()];
    let found = fs.check(&mut uses).await.unwrap();
    assert_eq!(found.fat_copies, 0, "{found:#?}");
    assert_eq!(found.oversized_files, 1);
}

#[tokio::test]
async fn a_buffer_that_is_too_small_is_refused() {
    let volume = Volume::new().await;
    let (mut fs, _) = mount(&volume.img).await;
    let mut uses = vec![0; fs.check_buffer_size() - 1];
    assert!(matches!(fs.check(&mut uses).await, Err(Error::InvalidInput)));
    assert!(matches!(fs.repair(&mut uses).await, Err(Error::InvalidInput)));
}

/// Other systems set the flag in the FAT as well as the one in the boot sector
#[tokio::test]
async fn a_volume_that_is_only_marked_dirty_becomes_clean() {
    let mut volume = Volume::new().await;
    mark_dirty(&mut volume.img);
    let (mut fs, buffer) = mount(&volume.img).await;
    assert!(fs.read_status_flags().await.unwrap().dirty());
    let mut uses = vec![0; fs.check_buffer_size()];
    assert!(fs.repair(&mut uses).await.unwrap().is_clean());
    drop(fs);
    let img = Fat32Image::parse(buffer.borrow().clone());
    let (fs, _) = mount(&img).await;
    assert!(!fs.read_status_flags().await.unwrap().dirty());
    for fat in 0..2 {
        assert_eq!(img.fat_get(fat, 1), FAT_EOC);
    }
}

#[tokio::test]
async fn lost_clusters_are_freed() {
    let mut volume = Volume::new().await;
    let [a, b, c] = volume.img.free_clusters(2, 3).try_into().unwrap();
    volume.img.fat_set_all(a, b);
    volume.img.fat_set_all(b, FAT_EOC);
    volume.img.fat_set_all(c, c);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(
        found,
        report(6, 2, |r| {
            r.lost_clusters = 3;
            r.free_count = true;
        })
    );
}

#[tokio::test]
async fn bad_clusters_are_left_alone() {
    let mut volume = Volume::new().await;
    let cluster = volume.img.free_clusters(2, 1)[0];
    volume.img.fat_set_all(cluster, FAT_BAD);
    let (repaired, _) = repair(&volume.img).await;
    assert_eq!(repaired.fat_get(0, cluster), FAT_BAD);
}

#[tokio::test]
async fn the_first_fat_is_copied_to_the_second() {
    let mut volume = Volume::new().await;
    let cluster = volume.chain("BOOT.BIN")[0];
    volume.img.fat_set(1, cluster, FAT_FREE);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(found, report(6, 2, |r| r.fat_copies = 1));
}

#[tokio::test]
async fn a_wrong_free_count_is_corrected() {
    let mut volume = Volume::new().await;
    volume.img.set_fsinfo_free_count(7);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(found, report(6, 2, |r| r.free_count = true));
}

#[tokio::test]
async fn clusters_after_the_end_of_a_file_are_freed() {
    let mut volume = Volume::new().await;
    let entry = volume.img.sfn(volume.root, "BOOT.BIN");
    volume.img.set_entry_size(entry, 600);
    volume.shorten("BOOT.BIN", 600);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!((found.oversized_files, found.lost_clusters), (1, 1));
}

#[tokio::test]
async fn an_empty_file_gives_back_its_clusters() {
    let mut volume = Volume::new().await;
    let entry = volume.img.sfn(volume.root, "BOOT.BIN");
    volume.img.set_entry_size(entry, 0);
    volume.shorten("BOOT.BIN", 0);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(found.oversized_files, 1);
}

/// Each way in which a chain can stop too early
#[tokio::test]
async fn a_file_with_a_damaged_chain_keeps_what_comes_before() {
    for link in [FAT_EOC, FAT_FREE, FAT_BAD, 1, 0x0FFF_FFF0] {
        let mut volume = Volume::new().await;
        let chain = volume.chain("BOOT.BIN");
        volume.img.fat_set_all(chain[1], link);
        // A cluster that is marked as bad is not a part of the file either
        let left = if link == FAT_BAD { 512 } else { 1024 };
        volume.shorten("BOOT.BIN", left);
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!(found.shortened_files, 1, "{link:#X}");
    }
}

#[tokio::test]
async fn a_file_whose_chain_loops_ends_before_the_loop() {
    let mut volume = Volume::new().await;
    let chain = volume.chain("BOOT.BIN");
    volume.img.fat_set_all(chain[1], chain[0]);
    volume.shorten("BOOT.BIN", 1024);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!((found.shortened_files, found.lost_clusters), (1, 1));
}

#[tokio::test]
async fn a_file_without_clusters_becomes_empty() {
    for cluster in [0, 1, 0x0FFF_FFF0] {
        let mut volume = Volume::new().await;
        let entry = volume.img.sfn(volume.root, "BOOT.BIN");
        volume.img.set_entry_first_cluster(entry, cluster);
        volume.shorten("BOOT.BIN", 0);
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!((found.shortened_files, found.lost_clusters), (1, 3), "{cluster:#X}");
    }
}

#[tokio::test]
async fn two_files_that_share_an_end_are_separated() {
    let mut volume = Volume::new().await;
    let (boot, log) = (volume.chain("BOOT.BIN"), volume.img.sfn(volume.root, "LOG.TXT"));
    volume.img.fat_set_all(volume.img.entry_first_cluster(log), boot[1]);
    volume.img.set_entry_size(log, 1500);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(found.shortened_files, 1);
}

/// A rename writes the new entry, and then deletes the old one
#[tokio::test]
async fn an_interrupted_rename_leaves_one_entry() {
    let mut volume = Volume::new().await;
    let entry = volume.img.entry(volume.img.sfn(volume.root, "BOOT.BIN"));
    let slot = volume.img.first_unused_slot(volume.data);
    volume.img.write(slot, &entry);
    volume.img.write(slot, b"NEW NAME");
    let content = volume.tree["BOOT.BIN"].clone();
    let (repaired, found) = repair(&volume.img).await;
    assert_eq!(found, report(6, 2, |r| r.removed_entries = 1));
    let mut tree = read_tree(&repaired).await;
    let kept = [tree.remove("BOOT.BIN"), tree.remove("DATA/NEW NAME.BIN")];
    assert_eq!(kept.iter().flatten().count(), 1);
    assert!(kept.into_iter().flatten().all(|c| c == content));
    volume.tree.remove("BOOT.BIN");
    assert!(tree == volume.tree);
}

#[tokio::test]
async fn an_interrupted_move_of_a_directory_leaves_one_entry() {
    let mut volume = Volume::new().await;
    let entry = volume.img.entry(volume.img.sfn(volume.data, "SUB"));
    let slot = volume.img.first_unused_slot(volume.root);
    volume.img.write(slot, &entry);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(found, report(6, 2, |r| r.removed_entries = 1));
}

/// The directory that loses everything in it is worse than a file that loses its end, even if the file comes first
#[tokio::test]
async fn a_file_does_not_take_the_cluster_of_a_directory() {
    let mut volume = Volume::new().await;
    let chain = volume.chain("BOOT.BIN");
    volume.img.fat_set_all(chain[0], volume.data);
    volume.shorten("BOOT.BIN", 512);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!((found.shortened_files, found.removed_entries), (1, 0));
}

#[tokio::test]
async fn a_directory_whose_chain_is_damaged_keeps_what_comes_before() {
    for link in [FAT_FREE, 1, 0x0FFF_FFF0] {
        let mut volume = Volume::new().await;
        volume.img.fat_set_all(volume.data, link);
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!(found.shortened_directories, 1, "{link:#X}");
    }
}

#[tokio::test]
async fn a_directory_does_not_take_the_cluster_of_another() {
    let volume = Volume::new().await;
    let (fs, buffer) = mount(&volume.img).await;
    fs.root_dir().create_dir("LATER").await.unwrap();
    fs.root_dir().create_dir("LATER/INSIDE").await.unwrap();
    fs.unmount().await.unwrap();
    let mut img = Fat32Image::parse(buffer.borrow().clone());
    let mut tree = volume.tree;
    tree.extend(["LATER", "LATER/INSIDE"].map(|path| (path.to_string(), None)));

    img.fat_set_all(volume.data, img.dir_cluster("LATER"));
    let found = assert_repaired(&img, &tree).await;
    assert_eq!((found.shortened_directories, found.removed_entries), (1, 0));
}

#[tokio::test]
async fn wrong_dot_entries_are_corrected() {
    for index in [0, 1] {
        let mut volume = Volume::new().await;
        let sub = volume.img.dir_cluster("DATA/SUB");
        let entry = volume.img.dir_slots(sub)[index];
        volume.img.set_entry_first_cluster(entry, 9);
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!(found, report(6, 2, |r| r.dot_entries = 1));
    }
}

/// Older versions of this crate wrote the entry in the parent before `.` and `..`
#[tokio::test]
async fn missing_dot_entries_are_written() {
    for missing in [0, 1] {
        let mut volume = Volume::new().await;
        let sub = volume.img.dir_cluster("DATA/SUB");
        for slot in volume.img.dir_slots(sub).into_iter().skip(missing) {
            volume.img.write(slot, &[0; 32]);
        }
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!(found, report(6, 2, |r| r.dot_entries = 1));
    }
}

/// A 0 at the start of an entry ends the directory, so none of the files after it are listed, and their clusters look lost
#[tokio::test]
async fn files_after_a_false_end_are_found_again() {
    let mut volume = Volume::new().await;
    let slots = volume.img.dir_slots(volume.root);
    assert_eq!(volume.img.entry(slots[0])[..11], *b"FSCKCORPUS ");
    for slot in [slots[0], volume.img.sfn(volume.root, "EMPTY.TXT"), slots[15]] {
        volume.img.write(slot, &[0; 32]);
    }
    volume.tree.remove("EMPTY.TXT");
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(
        found,
        report(5, 2, |r| {
            r.false_ends = 2;
            // That of the second one
            r.long_names = 1;
        })
    );
}

/// A directory whose first cluster is wrong can lead to the content of a file that starts with a 0
#[tokio::test]
async fn the_content_of_a_file_is_not_taken_for_a_directory() {
    let mut volume = Volume::new().await;
    let boot = volume.chain("BOOT.BIN")[0];
    let offset = volume.img.geom().cluster_offset(boot);
    volume.img.write(offset, &[0; 64]);
    let content = volume.img.read(offset, 512).to_vec();
    let sub = volume.img.sfn(volume.data, "SUB");
    volume.img.set_entry_first_cluster(sub, boot);
    let (repaired, found) = repair(&volume.img).await;
    assert_eq!(found.unrepaired, 1);
    assert_eq!(repaired.read(offset, 512), content);
}

#[tokio::test]
async fn a_directory_without_a_cluster_is_removed() {
    for cluster in [0, 1, 0x0FFF_FFF0] {
        let mut volume = Volume::new().await;
        let entry = volume.img.sfn(volume.data, "SUB");
        volume.img.set_entry_first_cluster(entry, cluster);
        volume.tree.remove("DATA/SUB");
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!((found.removed_entries, found.directories), (1, 1));
    }
}

#[tokio::test]
async fn one_dot_entry_is_enough_to_know_a_directory() {
    for (index, damage) in [(0, 0), (0, 0x99), (0, 0xE5), (1, 0x99), (1, 0xE5)] {
        let mut volume = Volume::new().await;
        let slot = volume.img.dir_slots(volume.data)[index];
        volume.img.write(slot, &[damage]);
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!(found, report(6, 2, |r| r.dot_entries = 1), "{index}, {damage:#X}");
    }
}

/// Nothing tells what is in the directory, so nothing is freed
#[tokio::test]
async fn a_directory_that_holds_something_else_is_left_alone() {
    let mut volume = Volume::new().await;
    let offset = volume.img.geom().cluster_offset(volume.data);
    volume.img.write(offset, &[0x41; 512]);
    let (repaired, found) = repair(&volume.img).await;
    assert_eq!(found.unrepaired, 1);
    assert!(found.lost_clusters > 0);
    assert_eq!(repaired.count_free_clusters(), volume.img.count_free_clusters());
    assert_eq!(
        repaired.entry(repaired.sfn(volume.root, "DATA")),
        volume.img.entry(volume.img.sfn(volume.root, "DATA"))
    );
}

#[tokio::test]
async fn an_entry_in_place_of_dot_dot_is_left_alone() {
    let mut volume = Volume::new().await;
    let slot = volume.img.dir_slots(volume.data)[1];
    volume.img.write(slot, b"A FILE  TXT\x20");
    let (repaired, found) = repair(&volume.img).await;
    assert_eq!(found.unrepaired, 1);
    assert_eq!(repaired.entry(slot)[..11], *b"A FILE  TXT");
}

/// A directory that grew into a cluster before it was zeroed holds whatever was there
#[tokio::test]
async fn stale_data_in_a_directory_is_removed() {
    let mut volume = Volume::new().await;
    let stale = volume.free_cluster(&file_content("stale", 512));
    let first_unused = volume.img.first_unused_slot(volume.data);
    let slots = volume.img.dir_slots(volume.data);
    for &slot in slots.iter().filter(|&&slot| slot >= first_unused) {
        volume.img.write(slot, &[dirent::DELETED]);
    }
    volume.img.fat_set_all(volume.data, stale);
    volume.img.fat_set_all(stale, FAT_EOC);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!((found.shortened_directories, found.lost_clusters), (1, 1));
}

#[tokio::test]
async fn rubbish_between_entries_is_removed() {
    let mut volume = Volume::new().await;
    let slot = volume.img.first_unused_slot(volume.data);
    volume.img.write(slot, &file_content("rubbish", 32));
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!(found, report(6, 2, |r| r.removed_entries = 1));
}

const LONG: &str = "DATA/sensor readings.txt";

impl Volume {
    /// The records of the name of [`LONG`], and its entry
    fn long_name(&self) -> (Vec<u64>, u64) {
        let entry = self.img.sfn(self.data, "SENSOR~1TXT");
        (self.img.lfn_run(self.data, entry), entry)
    }

    fn lose_long_name(&mut self) {
        let content = self.tree.remove(LONG).unwrap();
        self.tree.insert("DATA/SENSOR~1.TXT".to_string(), content);
    }
}

#[tokio::test]
async fn a_long_name_without_a_file_is_removed() {
    let mut volume = Volume::new().await;
    let (_, entry) = volume.long_name();
    volume.img.delete_entry(entry);
    volume.tree.remove(LONG);
    let found = assert_repaired(&volume.img, &volume.tree).await;
    assert_eq!((found.long_names, found.lost_clusters), (1, 1));
}

#[tokio::test]
async fn a_damaged_long_name_is_removed_and_the_file_kept() {
    type Damage = fn(&mut Fat32Image, &[u64]);
    let damages: [(&str, Damage); 4] = [
        ("checksum", |img, records| img.write(records[0] + 13, &[0x99])),
        ("first record gone", |img, records| img.delete_entry(records[0])),
        ("last record gone", |img, records| img.delete_entry(records[1])),
        ("order", |img, records| img.write(records[1], &[7])),
    ];
    for (what, damage) in damages {
        let mut volume = Volume::new().await;
        let (records, _) = volume.long_name();
        assert_eq!(records.len(), 2);
        damage(&mut volume.img, &records);
        volume.lose_long_name();
        let found = assert_repaired(&volume.img, &volume.tree).await;
        assert_eq!(found, report(6, 2, |r| r.long_names = 1), "{what}");
    }
}

/// The records of a name can be in two clusters
#[tokio::test]
async fn a_long_name_across_two_clusters_is_removed() {
    let volume = Volume::new().await;
    let (fs, buffer) = mount(&volume.img).await;
    let long = "a name that takes a lot of records, as many as there are in a whole cluster or even more than that, \
                so that it starts in one cluster of the directory and ends in the next one, whatever comes before it";
    fs.root_dir().create_file(&format!("DATA/SUB/{long}")).await.unwrap();
    fs.unmount().await.unwrap();
    let mut img = Fat32Image::parse(buffer.borrow().clone());
    let mut tree = volume.tree;
    let sub = img.dir_cluster("DATA/SUB");
    assert_eq!(img.chain(sub).len(), 2);
    let entry = img.sfn(sub, "ANAMET~1");
    img.delete_entry(entry);
    let found = assert_repaired(&img, &tree).await;
    assert_eq!(found, report(6, 2, |r| r.long_names = 1));

    img.write(entry, b"A");
    img.write(entry + 13, &[0]);
    let record = img.lfn_run(sub, entry)[3];
    img.write(record + 13, &[0x99]);
    tree.insert("DATA/SUB/ANAMET~1".to_string(), Some(Vec::new()));
    let found = assert_repaired(&img, &tree).await;
    assert_eq!(found, report(7, 2, |r| r.long_names = 1));
}

#[tokio::test]
async fn directories_inside_one_another_are_followed_up_to_a_limit() {
    for (depth, unrepaired) in [(129, 0), (131, 1)] {
        let volume = Volume::new().await;
        let (fs, buffer) = mount(&volume.img).await;
        let mut dir = fs.root_dir();
        for _ in 0..depth {
            dir = dir.create_dir("D").await.unwrap();
        }
        dir.create_file("F").await.unwrap();
        drop(dir);
        fs.stats().await.unwrap();
        fs.unmount().await.unwrap();
        let img = Fat32Image::parse(buffer.borrow().clone());
        let (repaired, found) = repair(&img).await;
        assert_eq!(found.unrepaired, unrepaired, "{depth} deep");
        assert_eq!(repaired.count_free_clusters(), img.count_free_clusters());
    }
}

// ####################################################################################################################
//                                                    RANDOM DAMAGE
// ####################################################################################################################

struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % end
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

/// How many volumes to damage, which `EMBEDDED_FATFS_REPAIR_SEEDS` overrides
fn seeds(default: u64) -> std::ops::Range<u64> {
    let seeds = std::env::var("EMBEDDED_FATFS_REPAIR_SEEDS").ok();
    0..seeds.map_or(default, |seeds| seeds.parse().unwrap())
}

/// [`repair`] holds each volume against the reference checker
#[tokio::test]
async fn random_damage_to_fat32_is_repaired() {
    let volume = Volume::new().await;
    let img = &volume.img;
    let dirs = [volume.root, volume.data, img.dir_cluster("DATA/SUB")];
    // Only where there is something to damage, as most of the volume is one file
    let clusters: Vec<u32> = dirs
        .into_iter()
        .chain(["BOOT.BIN", "LOG.TXT"].into_iter().flat_map(|name| volume.chain(name)))
        .chain(img.free_clusters(2, 3))
        .chain(volume.chain("HUGE.BIN").into_iter().take(2))
        .collect();

    for seed in seeds(300) {
        let mut random = Random(seed);
        let mut img = img.clone();
        for _ in 0..=random.below(6) {
            let cluster = random.pick(&clusters);
            let anything = random.below(1 << 28) as u32;
            match random.below(4) {
                0 | 1 => {
                    let another = random.pick(&clusters);
                    let value = random.pick(&[FAT_FREE, FAT_BAD, FAT_EOC, 1, anything, another]);
                    img.fat_set(random.pick(&[0, 0, 1]), cluster, value);
                }
                2 => {
                    let slot = img.geom().cluster_offset(random.pick(&dirs)) + random.below(8) as u64 * 32;
                    match random.below(3) {
                        0 => img.set_entry_first_cluster(slot, random.pick(&[0, anything, cluster])),
                        1 => img.set_entry_size(slot, random.pick(&[0, 1, 513, 5000, u32::MAX])),
                        _ => img.write(slot + random.below(32) as u64, &[random.below(256) as u8]),
                    }
                }
                _ => {
                    let offset = img.geom().cluster_offset(random.pick(&dirs)) + random.below(16) as u64 * 32;
                    let rubbish: Vec<u8> = (0..32).map(|_| random.below(256) as u8).collect();
                    img.write(offset, &rubbish);
                }
            }
        }
        println!("seed {seed}");
        let (repaired, report) = repair(&img).await;
        if report.unrepaired == 0 {
            // Everything that is left can be read
            read_tree(&repaired).await;
        }
    }
}

// ####################################################################################################################
//                                                EACH FAT TYPE AND EACH FAULT
// ####################################################################################################################

type Card = StreamSlice<BufStream<FaultyCard, BLOCK>>;
type CardFs = FileSystem<Card, NullTimeProvider, LossyOemCpConverter>;

const CARD_FILES: &[(&str, usize)] = &[
    ("LOG.BIN", 2000),
    ("DIR/another file.txt", 700),
    ("DIR/SUB/readings from today.csv", 1300),
    ("LAST.BIN", 5000),
];

async fn mount_card(medium: &Rc<std::cell::RefCell<Medium>>) -> CardFs {
    let card = FaultyCard(Rc::clone(medium));
    let partition = card.partition();
    let io = StreamSlice::new(BufStream::new(card), partition.start, partition.end)
        .await
        .unwrap();
    let options = FsOptions::new().time_provider(NullTimeProvider::new());
    CardFs::new(io, options).await.unwrap()
}

async fn card(fat_type: FatType) -> Rc<Vec<u8>> {
    let size = match fat_type {
        FatType::Fat12 => 1 << 20,
        FatType::Fat16 => 8 << 20,
        FatType::Fat32 => 40 << 20,
    };
    let mut disk = MemDisk::from_bytes(vec![0x41; size]);
    let buffer = disk.buffer();
    let options = FormatVolumeOptions::new()
        .fat_type(fat_type)
        .bytes_per_cluster(512)
        .fats(2);
    embedded_fatfs::format_volume(&mut disk, options).await.unwrap();

    let medium = Medium::new(&Rc::new(buffer.borrow().clone()));
    let fs = mount_card(&medium).await;
    assert_eq!(fs.fat_type(), fat_type);
    for dir in ["DIR", "DIR/SUB"] {
        fs.root_dir().create_dir(dir).await.unwrap();
    }
    for &(path, len) in CARD_FILES {
        let mut file = fs.root_dir().create_file(path).await.unwrap();
        file.write_all(&file_content(path, len)).await.unwrap();
        file.flush().await.unwrap();
    }
    fs.stats().await.unwrap();
    fs.unmount().await.unwrap();
    let mut bytes = buffer.borrow().clone();
    for (block, changed) in medium.borrow().changes() {
        bytes[block * BLOCK..][..BLOCK].copy_from_slice(changed);
    }
    Rc::new(bytes)
}

async fn read_card(fs: &CardFs) -> Tree {
    let mut tree = Tree::new();
    Box::pin(read_dir(fs.root_dir(), "", &mut tree)).await;
    tree
}

/// Where the FAT and the directories are, in bytes: everything before the files, which were written after them
fn metadata(fat_type: FatType) -> std::ops::Range<usize> {
    // After the boot sectors
    let start = if fat_type == FatType::Fat32 { 32 } else { 1 };
    let fats = match fat_type {
        FatType::Fat12 => 2 * 6,
        FatType::Fat16 => 2 * 63,
        FatType::Fat32 => 2 * 635,
    };
    start * BLOCK..(start + fats + 40) * BLOCK
}

#[tokio::test]
async fn random_damage_to_each_fat_type_is_repaired() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        let original = card(fat_type).await;
        // The bytes that hold something, or this would mostly damage free space
        let metadata: Vec<usize> = metadata(fat_type)
            .filter(|&at| ![0, 0x41].contains(&original[at]))
            .collect();
        for seed in seeds(200) {
            let mut random = Random(seed);
            let mut changes = Changes::new();
            for _ in 0..=random.below(5) {
                let at = random.pick(&metadata) + random.below(3);
                let block = changes
                    .entry(at / BLOCK)
                    .or_insert_with(|| original[at / BLOCK * BLOCK..][..BLOCK].try_into().unwrap());
                let anything = random.below(256) as u8;
                block[at % BLOCK] = random.pick(&[0, 1, 0xFF, 0xE5, anything]);
            }
            println!("{fat_type:?}, seed {seed}");
            let medium = Medium::with_changes(&original, changes);
            let mut fs = mount_card(&medium).await;
            let mut uses = vec![0; fs.check_buffer_size()];
            let found = fs.check(&mut uses).await.unwrap();
            let report = fs.repair(&mut uses).await.unwrap();
            assert_eq!(found, report);
            let again = fs.check(&mut uses).await.unwrap();
            assert_eq!(again.unrepaired, report.unrepaired, "{report:#?} {again:#?}");
            if report.unrepaired > 0 {
                continue;
            }
            assert!(again.is_clean(), "{again:#?}");

            // It still works, and stays whole
            let tree = read_card(&fs).await;
            let mut file = fs.root_dir().create_file("after the repair.txt").await.unwrap();
            file.truncate().await.unwrap();
            file.write_all(&[0x5A; 3000]).await.unwrap();
            file.flush().await.unwrap();
            drop(file);
            let found = fs.check(&mut uses).await.unwrap();
            assert!(found.is_clean(), "{report:#?} {found:#?}");
            fs.root_dir().remove("after the repair.txt").await.unwrap();
            assert!(fs.check(&mut uses).await.unwrap().is_clean());
            fs.unmount().await.unwrap();
            assert!(read_card(&mount_card(&medium).await).await == tree);
        }
    }
}

/// A power loss must not leave an entry that refers to a free cluster, as the next file to grow would take that cluster.
/// The entry is one block, the FAT is another, and they must reach the disk in this order.
#[tokio::test]
async fn clusters_are_free_only_after_no_entry_refers_to_them() {
    let mut volume = Volume::new().await;
    let entry = volume.img.sfn(volume.root, "BOOT.BIN");
    let first = volume.img.entry_first_cluster(entry);
    volume.img.set_entry_size(entry, 0);
    let original = Rc::new(volume.img.into_bytes());

    let medium = Medium::new(&original);
    let mut fs = mount_card(&medium).await;
    let mut uses = vec![0; fs.check_buffer_size()];
    medium.borrow_mut().forget_calls();
    assert!(fs.repair(&mut uses).await.unwrap().lost_clusters > 0);
    let calls = medium.borrow().calls().to_vec();

    for n in (0..calls.len()).filter(|&n| matches!(calls[n], Call::Write(_))) {
        let medium = Medium::new(&original);
        let mut fs = mount_card(&medium).await;
        medium.borrow_mut().fail_call(n, Fault::Gone);
        fs.repair(&mut uses).await.unwrap_err();
        let mut bytes = (*original).clone();
        for (block, changed) in medium.borrow().changes() {
            bytes[block * BLOCK..][..BLOCK].copy_from_slice(changed);
        }
        let img = Fat32Image::parse(bytes);
        assert!(
            img.entry_first_cluster(entry) == 0 || img.fat_get(0, first) != FAT_FREE,
            "call {n} of {}",
            calls.len()
        );
    }
}

/// The number of free clusters is kept in memory, and a repair that fails has changed it by an unknown amount.
#[tokio::test]
async fn the_free_clusters_are_counted_again_after_a_failed_repair() {
    let mut volume = Volume::new().await;
    // Lost clusters in different blocks of the FAT, of which the first is written before the last one is free
    let free = volume.img.free_clusters(2, 2001);
    for i in [0, 1000, 2000] {
        volume.img.fat_set_all(free[i], FAT_EOC);
    }
    volume.img.set_fsinfo_free_count(volume.img.count_free_clusters());
    let original = Rc::new(volume.img.into_bytes());

    let medium = Medium::new(&original);
    let mut fs = mount_card(&medium).await;
    let before = fs.stats().await.unwrap().free_clusters();
    let mut uses = vec![0; fs.check_buffer_size()];
    medium.borrow_mut().forget_calls();
    let lost = fs.repair(&mut uses).await.unwrap().lost_clusters;
    let calls = medium.borrow().calls().to_vec();

    let mut counts = Vec::new();
    for n in (0..calls.len()).filter(|&n| matches!(calls[n], Call::Write(_))) {
        let medium = Medium::new(&original);
        let mut fs = mount_card(&medium).await;
        fs.stats().await.unwrap();
        medium.borrow_mut().fail_call(n, Fault::Nothing);
        fs.repair(&mut uses).await.unwrap_err();
        medium.borrow_mut().reconnect();
        fs.flush().await.unwrap();

        let free = fs.stats().await.unwrap().free_clusters();
        let medium = Medium::with_changes(&original, medium.borrow().changes().clone());
        let expected = mount_card(&medium).await.stats().await.unwrap().free_clusters();
        assert_eq!(free, expected, "call {n} of {}", calls.len());
        counts.push(free);
    }
    // Before, while and after they were freed
    assert!(
        [before, before + 1, before + lost]
            .iter()
            .all(|count| counts.contains(count)),
        "{counts:?}"
    );
}

/// Damages of several kinds at once, so a repair has many steps
async fn damaged_card(fat_type: FatType) -> Rc<Vec<u8>> {
    let mut bytes = (*card(fat_type).await).clone();
    let find = |bytes: &[u8], name: &[u8; 11]| {
        bytes
            .chunks_exact(32)
            .position(|entry| entry[..11] == *name)
            .expect("an entry")
            * 32
    };
    // A second entry for a file, as a rename leaves it, and one for a directory
    let (log, sub) = (find(&bytes, b"LOG     BIN"), find(&bytes, b"SUB        "));
    let in_sub = find(&bytes, b"READIN~1CSV") + 32;
    let mut entry: [u8; 32] = bytes[log..][..32].try_into().unwrap();
    entry[..11].copy_from_slice(b"SECOND  BIN");
    bytes[in_sub..][..32].copy_from_slice(&entry);
    entry.copy_from_slice(&bytes[sub..][..32]);
    entry[..11].copy_from_slice(b"SECOND     ");
    bytes[in_sub + 32..][..32].copy_from_slice(&entry);
    // A file that is longer than its clusters, one that is shorter, and one without its long name
    let last = find(&bytes, b"LAST    BIN");
    bytes[last + 28..][..4].copy_from_slice(&9000_u32.to_le_bytes());
    let readings = find(&bytes, b"READIN~1CSV");
    bytes[readings + 28..][..4].copy_from_slice(&600_u32.to_le_bytes());
    let another = find(&bytes, b"ANOTHE~1TXT");
    bytes[another - 32 + 13] ^= 0xFF;
    Rc::new(bytes)
}

/// A repair that stops at any call to the disk, for each way in which that call can fail, must be one that another repair
/// finishes. With [`Fault::Gone`], that is a power loss at that point.
#[tokio::test]
async fn an_interrupted_repair_can_be_repeated() {
    for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
        let damaged = damaged_card(fat_type).await;
        let medium = Medium::new(&damaged);
        let mut fs = mount_card(&medium).await;
        let mut uses = vec![0; fs.check_buffer_size()];
        medium.borrow_mut().forget_calls();
        let report = fs.repair(&mut uses).await.unwrap();
        assert!(report.removed_entries == 2 && report.lost_clusters > 0 && report.unrepaired == 0);
        assert!(report.shortened_files == 1 && report.oversized_files == 1 && report.long_names == 1);
        let calls = medium.borrow().calls().to_vec();
        let expected = read_card(&fs).await;
        drop(fs);

        for (n, call) in calls.iter().enumerate() {
            // Most calls read the FAT, and one of these is like another
            let is_write = matches!(call, Call::Write(_));
            if !is_write && n % (calls.len() / 100 + 1) != 0 {
                continue;
            }
            for &fault in call.faults() {
                let what = format!("{fat_type:?}, {call:?} {n} of {}, {fault:?}", calls.len());
                let medium = Medium::new(&damaged);
                let mut fs = mount_card(&medium).await;
                medium.borrow_mut().fail_call(n, fault);
                let result = fs.repair(&mut uses).await;
                assert!(matches!(result, Err(Error::Io(_))), "{what}: {result:?}");
                medium.borrow_mut().reconnect();

                // After a restart
                let after_restart = Medium::with_changes(&damaged, medium.borrow().changes().clone());
                let mut other = mount_card(&after_restart).await;
                // And without one
                for (fs, medium) in [(&mut other, &after_restart), (&mut fs, &medium)] {
                    let report = fs.repair(&mut uses).await.unwrap();
                    assert_eq!(report.unrepaired, 0, "{what}");
                    assert!(fs.check(&mut uses).await.unwrap().is_clean(), "{what}");
                    assert!(read_card(fs).await == expected, "{what}");
                    let mounted = mount_card(medium).await;
                    assert!(!mounted.read_status_flags().await.unwrap().dirty(), "{what}");
                }
            }
        }
    }
}
