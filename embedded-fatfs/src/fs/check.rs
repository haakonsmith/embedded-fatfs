//! Finding and repairing damage to a volume.
//!
//! The first pass over the tree looks only at directories, and the second only at files. Each cluster belongs to
//! whatever claims it first, so a file with a damaged chain never takes the clusters of a directory, and with them
//! everything in it. Both passes go through the tree in the same order and come to the same decisions, so a check,
//! which changes nothing, finds exactly what a repair repairs.
//!
//! Each step of a repair leaves a volume that another repair can finish, as clusters are only freed once no directory
//! entry on the disk refers to them.

use super::{FileSystem, FAT_BLOCK_SIZE};
use crate::dir::lfn_checksum;
use crate::dir_entry::{FileAttributes, DIR_ENTRY_DELETED_FLAG, DIR_ENTRY_REALLY_E5_FLAG, DIR_ENTRY_SIZE, SFN_SIZE};
use crate::error::Error;
use crate::fs::{FatType, ReadWriteSeek};
use crate::io::SeekFrom;
use crate::table::{mark_fat_clean, read_fat, write_fat, FatValue, RESERVED_FAT_ENTRIES};

/// The most directories inside one another that can be followed. A path of 260 characters, the most that other systems
/// allow, has fewer than 130.
const MAX_DEPTH: usize = 130;

const ENTRY_SIZE: usize = DIR_ENTRY_SIZE as usize;
const DOT: &[u8; SFN_SIZE] = b".          ";
const DOT_DOT: &[u8; SFN_SIZE] = b"..         ";

/// What [`FileSystem::check`] found, or what [`FileSystem::repair`] repaired.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CheckReport {
    /// Files on the volume, without those in `removed_entries`.
    pub files: u32,
    /// Directories on the volume, without the root directory and those in `removed_entries`.
    pub directories: u32,
    /// Files that lost their end, as the clusters for it are missing or belong to something else. The size becomes that
    /// of what is left.
    pub shortened_files: u32,
    /// Directories that lost their end, with whatever was in it, as the clusters for it are missing, belong to something
    /// else, or hold something else.
    pub shortened_directories: u32,
    /// Entries that were removed: those that share all of their clusters with another, as after a rename that was
    /// interrupted, directories without a cluster, and data that is not an entry.
    pub removed_entries: u32,
    /// Files with more clusters than their size needs, as after a write that was interrupted. The rest are lost clusters.
    pub oversized_files: u32,
    /// Places where a directory seemed to end before its last entry. What comes after is found again.
    pub false_ends: u32,
    /// Directories in which `.` or `..` is wrong or missing.
    pub dot_entries: u32,
    /// Long names, or parts of one, that belong to no file. The file keeps its short name, if there is one.
    pub long_names: u32,
    /// Clusters that were in use but belong to nothing. They become free.
    pub lost_clusters: u32,
    /// Blocks of 512 bytes in which the copies of the FAT differ. The first copy is kept.
    pub fat_copies: u32,
    /// Whether the number of free clusters that the volume stores is wrong.
    pub free_count: bool,
    /// Directories that cannot be repaired: one whose cluster does not hold a directory, has another entry in place of
    /// `..`, or is more than 130 deep. They are left as they are. What they refer to is unknown, so no lost clusters are
    /// freed either, and the volume stays marked dirty.
    pub unrepaired: u32,
}

impl CheckReport {
    /// Whether nothing is wrong.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        *self
            == Self {
                files: self.files,
                directories: self.directories,
                ..Self::default()
            }
    }
}

impl<IO: ReadWriteSeek, TP, OCC> FileSystem<IO, TP, OCC> {
    /// The size in bytes of the buffer that [`check`](Self::check) and [`repair`](Self::repair) need: 2 bits for each
    /// cluster.
    pub fn check_buffer_size(&self) -> usize {
        (self.total_clusters + RESERVED_FAT_ENTRIES).div_ceil(4) as usize
    }

    /// Looks for damage, and changes nothing.
    ///
    /// The contents of `buffer` do not matter.
    ///
    /// # Errors
    ///
    /// * `Error::InvalidInput` if `buffer` is smaller than [`check_buffer_size`](Self::check_buffer_size).
    /// * `Error::Io` if the underlying storage object returned an I/O error.
    pub async fn check(&mut self, buffer: &mut [u8]) -> Result<CheckReport, Error<IO::Error>> {
        self.flush_fat().await?;
        let (report, _) = Checker::new(self, buffer, false)?.run().await?;
        Ok(report)
    }

    /// Repairs the volume, and marks it clean if everything could be repaired.
    ///
    /// A file or directory is only removed if none of its clusters are its own. Two that share clusters cannot both be
    /// right, and nothing tells which one is, so the first one found keeps them. Use [`check`](Self::check) first to
    /// find out what would change.
    ///
    /// A repair that was interrupted, by an error or a power loss, can be repeated.
    ///
    /// The contents of `buffer` do not matter.
    ///
    /// # Errors
    ///
    /// * `Error::InvalidInput` if `buffer` is smaller than [`check_buffer_size`](Self::check_buffer_size).
    /// * `Error::Io` if the underlying storage object returned an I/O error.
    pub async fn repair(&mut self, buffer: &mut [u8]) -> Result<CheckReport, Error<IO::Error>> {
        self.flush_fat().await?;
        let result = match Checker::new(self, buffer, true) {
            Ok(checker) => checker.run().await,
            Err(err) => return Err(err),
        };
        if result.is_err() {
            // Some clusters can be free by now
            self.fs_info.borrow_mut().map_free_clusters(|_| None);
        }
        let (report, free_clusters) = self.after_change(result)?;

        {
            let mut fs_info = self.fs_info.borrow_mut();
            if fs_info.free_cluster_count != Some(free_clusters) {
                fs_info.set_free_cluster_count(free_clusters);
            }
        }
        if report.unrepaired == 0 {
            mark_fat_clean(&mut self.fat_slice(), self.fat_type).await?;
            self.bpb.clear_dirty_flag();
            self.needs_check.set(false);
        } else {
            self.needs_check.set(true);
        }
        self.flush().await?;
        Ok(report)
    }
}

/// What a cluster is used for, as far as is known
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Unknown = 0,
    /// Part of a directory that the second pass has not been to
    Directory = 1,
    Taken = 2,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Directories,
    Files,
}

/// The place of an entry. The cluster is 0 in the root directory of a FAT12 or FAT16 volume, which is not in a cluster.
#[derive(Clone, Copy)]
struct Slot {
    cluster: u32,
    index: u32,
}

/// A directory that the walk is in
#[derive(Clone, Copy)]
struct Level {
    /// What `..` holds in the directories in this one: its first cluster, or 0 for the root directory
    cluster: u32,
    /// Where to go on
    next: Option<Slot>,
}

/// The first two entries of a directory, and what they say about the rest
struct DotEntries {
    first: Entry,
    second: Entry,
}

impl DotEntries {
    fn has_dot(&self) -> bool {
        self.first.is_dot_entry(DOT)
    }

    fn has_dot_dot(&self) -> bool {
        self.second.is_dot_entry(DOT_DOT)
    }

    /// Whether the second is missing, and an entry of something else is in its place.
    fn is_second_taken(&self) -> bool {
        !self.has_dot_dot() && self.second.is_file_or_dir()
    }
}

/// Entries after one another
#[derive(Clone, Copy)]
struct Run {
    start: Slot,
    len: u32,
}

/// The records of a long name before the entry they belong to
#[derive(Clone, Copy)]
struct LongName {
    records: Run,
    /// The number of the next record, which count down to 1
    next_order: u8,
    checksum: u8,
    valid: bool,
}

impl LongName {
    const LAST_FLAG: u8 = 0x40;
    const MAX_RECORDS: u8 = 20;

    fn belongs_to(&self, short_name: &[u8; SFN_SIZE]) -> bool {
        self.valid && self.next_order == 0 && self.checksum == lfn_checksum(short_name)
    }
}

/// The bytes of an entry, of which a repair only changes the cluster and the size
#[derive(Clone, Copy)]
struct Entry([u8; ENTRY_SIZE]);

impl Entry {
    const ATTRIBUTES: usize = 11;
    const RECORD_TYPE: usize = 12;
    const CHECKSUM: usize = 13;
    const CLUSTER_HI: usize = 20;
    const CLUSTER_LO: usize = 26;
    const SIZE: usize = 28;

    fn name(&self) -> &[u8; SFN_SIZE] {
        self.0[..SFN_SIZE].try_into().expect("the name is this long")
    }

    fn is_end(&self) -> bool {
        self.0[0] == 0
    }

    fn is_deleted(&self) -> bool {
        self.0[0] == DIR_ENTRY_DELETED_FLAG
    }

    fn attributes(&self) -> FileAttributes {
        FileAttributes::from_bits_truncate(self.0[Self::ATTRIBUTES])
    }

    fn is_long_name(&self) -> bool {
        self.attributes().contains(FileAttributes::LFN)
    }

    fn is_volume_label(&self) -> bool {
        self.attributes().contains(FileAttributes::VOLUME_ID)
    }

    fn is_dir(&self) -> bool {
        self.attributes().contains(FileAttributes::DIRECTORY)
    }

    /// Whether this is the `.` or `..` entry that `name` says.
    fn is_dot_entry(&self, name: &[u8; SFN_SIZE]) -> bool {
        self.name() == name && self.is_dir()
    }

    /// This entry, under another name and for another cluster
    fn renamed(mut self, name: &[u8; SFN_SIZE], cluster: u32, fat_type: FatType) -> Self {
        self.0[..SFN_SIZE].copy_from_slice(name);
        self.set_cluster(cluster, fat_type);
        self
    }

    /// Whether this is the entry of a file or a directory, or a volume label, and not damaged.
    fn is_file_or_dir(&self) -> bool {
        !self.is_end() && !self.is_deleted() && !self.is_long_name() && self.is_valid()
    }

    /// Whether this can be a record of a long name.
    fn is_valid_record(&self) -> bool {
        let records = self.0[0] & !LongName::LAST_FLAG;
        (1..=LongName::MAX_RECORDS).contains(&records)
            && self.0[Self::RECORD_TYPE] == 0
            && self.0[Self::CLUSTER_LO..][..2] == [0, 0]
    }

    /// Whether this can be an entry, rather than other data that ended up in a directory.
    ///
    /// Only what no system writes counts against it: a file must not be removed because its name is unusual.
    fn is_valid(&self) -> bool {
        let first = self.0[0];
        FileAttributes::from_bits(self.0[Self::ATTRIBUTES]).is_some()
            && !(self.is_dir() && self.is_volume_label())
            && first != b' '
            && (first >= b' ' || first == DIR_ENTRY_REALLY_E5_FLAG)
            && self.name()[1..].iter().all(|&c| c >= b' ')
            && (self.is_volume_label() || !self.name().iter().any(|c| b"\"*./:<>?\\|".contains(c)))
    }

    fn cluster(&self, fat_type: FatType) -> u32 {
        let half = |at: usize| u32::from(u16::from_le_bytes([self.0[at], self.0[at + 1]]));
        match fat_type {
            FatType::Fat32 => half(Self::CLUSTER_HI) << 16 | half(Self::CLUSTER_LO),
            FatType::Fat12 | FatType::Fat16 => half(Self::CLUSTER_LO),
        }
    }

    fn set_cluster(&mut self, cluster: u32, fat_type: FatType) {
        let [a, b, c, d] = cluster.to_le_bytes();
        self.0[Self::CLUSTER_LO..][..2].copy_from_slice(&[a, b]);
        if fat_type == FatType::Fat32 {
            self.0[Self::CLUSTER_HI..][..2].copy_from_slice(&[c, d]);
        }
    }

    fn size(&self) -> u32 {
        u32::from_le_bytes(self.0[Self::SIZE..].try_into().expect("the size is 4 bytes"))
    }

    fn set_size(&mut self, size: u32) {
        self.0[Self::SIZE..].copy_from_slice(&size.to_le_bytes());
    }
}

struct Checker<'a, IO: ReadWriteSeek, TP, OCC> {
    fs: &'a FileSystem<IO, TP, OCC>,
    /// A [`Use`] for each cluster, in 2 bits
    uses: &'a mut [u8],
    repair: bool,
    report: CheckReport,
    /// Clusters in use that were free in the FAT, and are not any more
    allocated: u32,
}

impl<'a, IO: ReadWriteSeek, TP, OCC> Checker<'a, IO, TP, OCC> {
    fn new(fs: &'a FileSystem<IO, TP, OCC>, buffer: &'a mut [u8], repair: bool) -> Result<Self, Error<IO::Error>> {
        let uses = buffer.get_mut(..fs.check_buffer_size()).ok_or(Error::InvalidInput)?;
        uses.fill(0);
        Ok(Self {
            fs,
            uses,
            repair,
            report: CheckReport::default(),
            allocated: 0,
        })
    }

    /// Returns the report, and how many clusters are free now.
    async fn run(mut self) -> Result<(CheckReport, u32), Error<IO::Error>> {
        self.compare_fats().await?;
        self.walk(Pass::Directories).await?;
        self.walk(Pass::Files).await?;
        if self.repair {
            // No entry may refer to a cluster by the time it is free
            self.fs.flush_disk().await?;
        }
        let free_clusters = self.free_lost_clusters().await?;
        Ok((self.report, free_clusters))
    }

    fn use_of(&self, cluster: u32) -> Use {
        match self.uses[cluster as usize / 4] >> (cluster % 4 * 2) & 3 {
            0 => Use::Unknown,
            1 => Use::Directory,
            _ => Use::Taken,
        }
    }

    fn set_use(&mut self, cluster: u32, new: Use) {
        let shift = cluster % 4 * 2;
        let byte = &mut self.uses[cluster as usize / 4];
        *byte = *byte & !(3 << shift) | (new as u8) << shift;
    }

    /// Claims a cluster, and returns what the FAT says about it. `None` if it cannot be part of anything else.
    async fn claim(&mut self, cluster: u32, new: Use) -> Result<Option<FatValue>, Error<IO::Error>> {
        if !self.fs.is_valid_cluster(cluster) || self.use_of(cluster) != Use::Unknown {
            return Ok(None);
        }
        let value = self.fat_value(cluster).await?;
        if value == FatValue::Bad {
            return Ok(None);
        }
        self.set_use(cluster, new);
        Ok(Some(value))
    }

    async fn fat_value(&self, cluster: u32) -> Result<FatValue, Error<IO::Error>> {
        read_fat(&mut self.fs.fat_slice(), self.fs.fat_type, cluster).await
    }

    async fn set_fat_value(&self, cluster: u32, value: FatValue) -> Result<(), Error<IO::Error>> {
        write_fat(&mut self.fs.fat_slice(), self.fs.fat_type, cluster, value).await
    }

    /// Ends a chain at `cluster`, for which the FAT holds `value`.
    async fn end_chain(&mut self, cluster: u32, value: FatValue) -> Result<(), Error<IO::Error>> {
        if self.repair && value != FatValue::EndOfChain {
            self.set_fat_value(cluster, FatValue::EndOfChain).await?;
            if value == FatValue::Free {
                self.allocated += 1;
            }
        }
        Ok(())
    }

    // ################################################################################################################
    //                                                    ENTRIES
    // ################################################################################################################

    fn slots_in(&self, cluster: u32) -> u32 {
        let bytes = match cluster {
            0 => self.fs.bpb.bytes_from_sectors(self.fs.root_dir_sectors) as u32,
            _ => self.fs.cluster_size(),
        };
        bytes / DIR_ENTRY_SIZE
    }

    fn position(&self, slot: Slot) -> Result<u64, Error<IO::Error>> {
        let start = match slot.cluster {
            0 => self
                .fs
                .offset_from_sector(self.fs.first_data_sector - self.fs.root_dir_sectors),
            cluster => self.fs.offset_from_cluster(cluster)?,
        };
        Ok(start + u64::from(slot.index * DIR_ENTRY_SIZE))
    }

    async fn read(&self, slot: Slot) -> Result<Entry, Error<IO::Error>> {
        let position = self.position(slot)?;
        let mut entry = [0; ENTRY_SIZE];
        let mut disk = self.fs.disk.borrow_mut();
        disk.seek(SeekFrom::Start(position)).await?;
        disk.read_exact(&mut entry).await?;
        Ok(Entry(entry))
    }

    /// Writes over the start of the entry at `slot`, and on into those after it.
    async fn write(&self, slot: Slot, bytes: &[u8]) -> Result<(), Error<IO::Error>> {
        let position = self.position(slot)?;
        self.fs.set_dirty_flag(true).await?;
        let mut disk = self.fs.disk.borrow_mut();
        disk.seek(SeekFrom::Start(position)).await?;
        disk.write_all(bytes).await?;
        Ok(())
    }

    /// Removes an entry. Its long name goes last, as it is found by its short name until then.
    async fn remove(&mut self, slot: Slot, long_name: Option<LongName>) -> Result<(), Error<IO::Error>> {
        self.report.removed_entries += 1;
        if self.repair {
            self.write(slot, &[DIR_ENTRY_DELETED_FLAG]).await?;
            if let Some(long_name) = long_name {
                self.mark_deleted(long_name.records).await?;
            }
        }
        Ok(())
    }

    async fn mark_deleted(&self, run: Run) -> Result<(), Error<IO::Error>> {
        let mut slot = run.start;
        for left in (0..run.len).rev() {
            self.write(slot, &[DIR_ENTRY_DELETED_FLAG]).await?;
            if left == 0 {
                break;
            }
            slot.index += 1;
            if slot.index == self.slots_in(slot.cluster) {
                // The entries were found by way of this link, so it is there
                let FatValue::Data(cluster) = self.fat_value(slot.cluster).await? else {
                    return Err(Error::CorruptedFileSystem);
                };
                slot = Slot { cluster, index: 0 };
            }
        }
        Ok(())
    }

    /// Handles records that belong to no entry.
    async fn drop_long_name(&mut self, long_name: Option<LongName>, pass: Pass) -> Result<(), Error<IO::Error>> {
        if let (Some(long_name), Pass::Directories) = (long_name, pass) {
            self.report.long_names += 1;
            if self.repair {
                self.mark_deleted(long_name.records).await?;
            }
        }
        Ok(())
    }

    /// Adds a record to the long name before it, or starts another.
    async fn add_record(
        &mut self,
        long_name: Option<LongName>,
        slot: Slot,
        record: &Entry,
        pass: Pass,
    ) -> Result<LongName, Error<IO::Error>> {
        let order = record.0[0];
        let checksum = record.0[Entry::CHECKSUM];
        let records = order & !LongName::LAST_FLAG;
        if order & LongName::LAST_FLAG != 0 && (1..=LongName::MAX_RECORDS).contains(&records) {
            self.drop_long_name(long_name, pass).await?;
            return Ok(LongName {
                records: Run { start: slot, len: 1 },
                next_order: records - 1,
                checksum,
                valid: true,
            });
        }
        Ok(match long_name {
            Some(long_name) => LongName {
                records: Run {
                    len: long_name.records.len + 1,
                    ..long_name.records
                },
                next_order: long_name.next_order.saturating_sub(1),
                valid: long_name.valid && long_name.next_order == order && long_name.checksum == checksum,
                checksum,
            },
            None => LongName {
                records: Run { start: slot, len: 1 },
                next_order: 0,
                checksum,
                valid: false,
            },
        })
    }

    // ################################################################################################################
    //                                                     THE TREE
    // ################################################################################################################

    async fn walk(&mut self, pass: Pass) -> Result<(), Error<IO::Error>> {
        let root = match self.fs.fat_type {
            FatType::Fat12 | FatType::Fat16 => 0,
            FatType::Fat32 => self.fs.bpb.root_dir_first_cluster,
        };
        if root != 0 {
            if !self.fs.is_valid_cluster(root) {
                return Err(Error::CorruptedFileSystem);
            }
            // Whatever the FAT says about it, as nothing else can be the root directory
            self.set_use(root, Use::Taken);
        }

        let mut levels = [Level { cluster: 0, next: None }; MAX_DEPTH];
        levels[0].next = Some(Slot {
            cluster: root,
            index: 0,
        });
        let mut depth = 0;
        loop {
            let Some(cluster) = self.scan(&mut levels[depth], pass).await? else {
                if depth == 0 {
                    return Ok(());
                }
                depth -= 1;
                continue;
            };
            if depth + 1 == MAX_DEPTH {
                if pass == Pass::Directories {
                    warn!("the directory at cluster {} is too deep to check", cluster);
                    self.report.unrepaired += 1;
                }
                continue;
            }
            depth += 1;
            levels[depth] = Level {
                cluster,
                next: Some(self.first_entry(cluster).await?),
            };
        }
    }

    /// Returns where the entries of a directory start, after `.` and `..`.
    async fn first_entry(&self, cluster: u32) -> Result<Slot, Error<IO::Error>> {
        let is_second_taken = self.dot_entries(cluster).await?.is_second_taken();
        let index = if is_second_taken { 1 } else { 2 };
        Ok(Slot { cluster, index })
    }

    async fn dot_entries(&self, cluster: u32) -> Result<DotEntries, Error<IO::Error>> {
        Ok(DotEntries {
            first: self.read(Slot { cluster, index: 0 }).await?,
            second: self.read(Slot { cluster, index: 1 }).await?,
        })
    }

    /// Goes through a directory until the next directory in it, and returns the first cluster of that.
    async fn scan(&mut self, level: &mut Level, pass: Pass) -> Result<Option<u32>, Error<IO::Error>> {
        let mut long_name = None;
        let mut end: Option<Run> = None;
        while let Some(slot) = level.next {
            let mut entry = self.read(slot).await?;
            level.next = if slot.index + 1 < self.slots_in(slot.cluster) {
                Some(Slot {
                    index: slot.index + 1,
                    ..slot
                })
            } else if slot.cluster == 0 {
                None
            } else {
                let next = self.follow(slot.cluster, pass).await?;
                next.map(|cluster| Slot { cluster, index: 0 })
            };

            if entry.is_end() {
                // Nothing should come after this, but every cluster is zeroed before it joins a directory. If something
                // does, what was here before it is damaged, and the rest is still good.
                let end = end.get_or_insert(Run { start: slot, len: 0 });
                end.len += 1;
                continue;
            }
            if let (Some(end), Pass::Directories) = (end.take(), pass) {
                warn!("a directory goes on after its end");
                self.report.false_ends += 1;
                if self.repair {
                    self.mark_deleted(end).await?;
                }
            }
            if entry.is_deleted() {
                self.drop_long_name(long_name.take(), pass).await?;
                continue;
            }
            if entry.is_long_name() {
                long_name = Some(self.add_record(long_name, slot, &entry, pass).await?);
                continue;
            }
            let mut long_name = long_name.take();
            if long_name.is_some_and(|long_name| !long_name.belongs_to(entry.name())) {
                self.drop_long_name(long_name.take(), pass).await?;
            }

            if !entry.is_valid() {
                if pass == Pass::Directories {
                    warn!("{:?} is not an entry", entry.0);
                    self.remove(slot, long_name).await?;
                }
                continue;
            }
            if entry.is_volume_label() {
                continue;
            }
            match (entry.is_dir(), pass) {
                (true, Pass::Directories) => {
                    if let Some(cluster) = self.check_directory(level.cluster, slot, &entry, long_name).await? {
                        return Ok(Some(cluster));
                    }
                }
                (true, Pass::Files) => {
                    let cluster = entry.cluster(self.fs.fat_type);
                    if self.fs.is_valid_cluster(cluster) && self.use_of(cluster) == Use::Directory {
                        self.set_use(cluster, Use::Taken);
                        return Ok(Some(cluster));
                    }
                }
                (false, Pass::Directories) => {}
                (false, Pass::Files) => self.check_file(slot, &mut entry, long_name).await?,
            }
        }
        self.drop_long_name(long_name, pass).await?;
        Ok(None)
    }

    /// Returns the cluster after `cluster` in a directory, and ends the directory there if its chain is damaged.
    async fn follow(&mut self, cluster: u32, pass: Pass) -> Result<Option<u32>, Error<IO::Error>> {
        let value = self.fat_value(cluster).await?;
        if value == FatValue::EndOfChain {
            return Ok(None);
        }
        if let FatValue::Data(next) = value {
            if self.fs.is_valid_cluster(next) && self.continues_directory(next).await? {
                let is_next = match pass {
                    Pass::Directories => self.claim(next, Use::Directory).await?.is_some(),
                    Pass::Files => self.use_of(next) == Use::Directory,
                };
                if is_next {
                    if pass == Pass::Files {
                        self.set_use(next, Use::Taken);
                    }
                    return Ok(Some(next));
                }
            }
        }
        if pass == Pass::Directories {
            warn!("a directory ends at cluster {}, as its chain is damaged", cluster);
            self.report.shortened_directories += 1;
            self.end_chain(cluster, value).await?;
        }
        Ok(None)
    }

    /// Whether `cluster` holds entries, and is not the first of a directory. A damaged chain can lead to anything, such as
    /// the content of a file, which must not be repaired as if it was a directory.
    async fn continues_directory(&self, cluster: u32) -> Result<bool, Error<IO::Error>> {
        let (mut good, mut bad) = (0, 0);
        for index in 0..self.slots_in(cluster) {
            let entry = self.read(Slot { cluster, index }).await?;
            if index == 0 && entry.is_dot_entry(DOT) {
                return Ok(false);
            }
            if entry.is_end() || entry.is_deleted() {
                continue;
            }
            if entry.is_file_or_dir() || (entry.is_long_name() && entry.is_valid_record()) {
                good += 1;
            } else {
                bad += 1;
            }
        }
        // A few of them can be damaged
        Ok(bad <= good)
    }

    async fn is_blank(&self, cluster: u32) -> Result<bool, Error<IO::Error>> {
        for index in 0..self.slots_in(cluster) {
            if self.read(Slot { cluster, index }).await?.0 != [0; ENTRY_SIZE] {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Checks a directory in the one at cluster `parent`. Returns its first cluster if its entries can be read.
    async fn check_directory(
        &mut self,
        parent: u32,
        slot: Slot,
        entry: &Entry,
        long_name: Option<LongName>,
    ) -> Result<Option<u32>, Error<IO::Error>> {
        let fat_type = self.fs.fat_type;
        let cluster = entry.cluster(fat_type);
        let Some(mut value) = self.claim(cluster, Use::Directory).await? else {
            warn!("directory {:?} has no cluster of its own", entry.name());
            self.remove(slot, long_name).await?;
            return Ok(None);
        };
        self.report.directories += 1;

        let found = self.dot_entries(cluster).await?;
        // Without either of them this is a directory only if nothing was written to it yet, which older versions of this
        // crate did after the entry for it
        if !found.has_dot() && !found.has_dot_dot() && !self.is_blank(cluster).await? {
            warn!("directory {:?} does not hold entries", entry.name());
            self.report.unrepaired += 1;
            // Its clusters are kept, and the second pass does not go there
            self.set_use(cluster, Use::Taken);
            while let FatValue::Data(next) = value {
                let Some(next_value) = self.claim(next, Use::Taken).await? else {
                    break;
                };
                value = next_value;
            }
            return Ok(None);
        }
        if found.is_second_taken() {
            warn!("directory {:?} has another entry in place of ..", entry.name());
            self.report.unrepaired += 1;
            return Ok(Some(cluster));
        }

        if found.has_dot()
            && found.first.cluster(fat_type) == cluster
            && found.has_dot_dot()
            && found.second.cluster(fat_type) == parent
        {
            return Ok(Some(cluster));
        }
        self.report.dot_entries += 1;
        if self.repair {
            let first = if found.has_dot() { found.first } else { *entry };
            let second = if found.has_dot_dot() { found.second } else { *entry };
            let mut both = [0; 2 * ENTRY_SIZE];
            both[..ENTRY_SIZE].copy_from_slice(&first.renamed(DOT, cluster, fat_type).0);
            both[ENTRY_SIZE..].copy_from_slice(&second.renamed(DOT_DOT, parent, fat_type).0);
            self.write(Slot { cluster, index: 0 }, &both).await?;
        }
        Ok(Some(cluster))
    }

    async fn check_file(
        &mut self,
        slot: Slot,
        entry: &mut Entry,
        long_name: Option<LongName>,
    ) -> Result<(), Error<IO::Error>> {
        let fat_type = self.fs.fat_type;
        let first = entry.cluster(fat_type);
        let needed = self.fs.clusters_from_bytes(u64::from(entry.size()));
        if needed == 0 || !self.fs.is_valid_cluster(first) {
            self.report.files += 1;
            match (needed, first) {
                (0, 0) => return Ok(()),
                (0, _) => self.report.oversized_files += 1,
                _ => {
                    warn!("file {:?} has no clusters", entry.name());
                    self.report.shortened_files += 1;
                }
            }
            entry.set_cluster(0, fat_type);
            entry.set_size(0);
            return self.write_entry(slot, entry).await;
        }
        let Some(mut value) = self.claim(first, Use::Taken).await? else {
            warn!("file {:?} has no cluster of its own", entry.name());
            return self.remove(slot, long_name).await;
        };
        self.report.files += 1;

        let mut cluster = first;
        for clusters in 1..needed {
            let next = match value {
                FatValue::Data(next) => self.claim(next, Use::Taken).await?.map(|value| (next, value)),
                _ => None,
            };
            let Some(next) = next else {
                warn!("file {:?} has {} of {} clusters", entry.name(), clusters, needed);
                self.report.shortened_files += 1;
                self.end_chain(cluster, value).await?;
                // Less than the size it has now, so it fits
                entry.set_size(self.fs.bytes_from_clusters(clusters) as u32);
                return self.write_entry(slot, entry).await;
            };
            (cluster, value) = next;
        }
        if value != FatValue::EndOfChain {
            self.report.oversized_files += 1;
            self.end_chain(cluster, value).await?;
        }
        Ok(())
    }

    async fn write_entry(&self, slot: Slot, entry: &Entry) -> Result<(), Error<IO::Error>> {
        if self.repair {
            self.write(slot, &entry.0).await?;
        }
        Ok(())
    }

    // ################################################################################################################
    //                                                     THE FAT
    // ################################################################################################################

    /// Makes the other copies of the FAT the same as the first.
    async fn compare_fats(&mut self) -> Result<(), Error<IO::Error>> {
        let bpb = &self.fs.bpb;
        if !bpb.mirroring_enabled() || bpb.fats < 2 {
            return Ok(());
        }
        let size = bpb.bytes_from_sectors(bpb.sectors_per_fat());
        let first_copy = bpb.bytes_from_sectors(bpb.reserved_sectors());
        let mut other = [0; FAT_BLOCK_SIZE];
        for start in (0..size).step_by(FAT_BLOCK_SIZE) {
            let mut differs = false;
            for copy in 1..u64::from(bpb.fats) {
                let block = self.fs.fat_block(start).await?;
                let mut disk = self.fs.disk.borrow_mut();
                disk.seek(SeekFrom::Start(first_copy + copy * size + start)).await?;
                disk.read_exact(&mut other).await?;
                differs |= block.data.0 != other;
            }
            if differs {
                self.report.fat_copies += 1;
                if self.repair {
                    self.fs.set_dirty_flag(true).await?;
                    self.fs.fat_block(start).await?.dirty = true;
                    self.fs.flush_fat().await?;
                }
            }
        }
        Ok(())
    }

    /// Frees the clusters that nothing claimed, and returns how many are free then.
    async fn free_lost_clusters(&mut self) -> Result<u32, Error<IO::Error>> {
        let mut free = 0;
        for cluster in RESERVED_FAT_ENTRIES..self.fs.total_clusters + RESERVED_FAT_ENTRIES {
            match self.fat_value(cluster).await? {
                FatValue::Free => free += 1,
                FatValue::Data(_) | FatValue::EndOfChain if self.use_of(cluster) == Use::Unknown => {
                    self.report.lost_clusters += 1;
                }
                _ => {}
            }
        }
        // Counted before anything is freed, to compare it with the number the volume had
        let known = self.fs.fs_info.borrow().free_cluster_count;
        self.report.free_count = known.is_some_and(|known| known != free + self.allocated);

        if !self.repair || self.report.unrepaired != 0 {
            return Ok(free);
        }
        let mut left = self.report.lost_clusters;
        for cluster in RESERVED_FAT_ENTRIES..self.fs.total_clusters + RESERVED_FAT_ENTRIES {
            if left == 0 {
                break;
            }
            if self.use_of(cluster) == Use::Unknown
                && matches!(self.fat_value(cluster).await?, FatValue::Data(_) | FatValue::EndOfChain)
            {
                self.set_fat_value(cluster, FatValue::Free).await?;
                left -= 1;
            }
        }
        Ok(free + self.report.lost_clusters)
    }
}
