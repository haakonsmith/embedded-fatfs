use core::borrow::BorrowMut;
use core::cell::{Cell, RefCell, RefMut};
use core::char;
use core::cmp;
use core::fmt::Debug;
use core::marker::PhantomData;
use core::ops::Range;
use core::u32;

#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "std")]
use embedded_io_adapters::tokio_1::FromTokio;

use crate::boot_sector::{format_boot_sector, BiosParameterBlock, BootSector};
use crate::dir::{Dir, DirRawStream};
use crate::dir_entry::{DirFileEntryData, FileAttributes, SFN_PADDING, SFN_SIZE};
use crate::error::Error;
use crate::file::File;
use crate::io::{self, IoBase, Read, ReadLeExt, Seek, SeekFrom, Write, WriteLeExt};
use crate::table::{
    alloc_cluster, count_free_clusters, format_fat, link_cluster, read_fat_flags, ClusterIterator, RESERVED_FAT_ENTRIES,
};
use crate::time::{DefaultTimeProvider, TimeProvider};

mod check;

pub use check::CheckReport;

// FAT implementation based on:
//   http://wiki.osdev.org/FAT
//   https://www.win.tue.nl/~aeb/linux/fs/fat/fat-1.html

/// A type of FAT filesystem.
///
/// `FatType` values are based on the size of File Allocation Table entry.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum FatType {
    /// 12 bits per FAT entry
    Fat12,
    /// 16 bits per FAT entry
    Fat16,
    /// 32 bits per FAT entry
    Fat32,
}

impl FatType {
    const FAT16_MIN_CLUSTERS: u32 = 4085;
    const FAT32_MIN_CLUSTERS: u32 = 65525;
    const FAT32_MAX_CLUSTERS: u32 = 0x0FFF_FFF4;

    pub(crate) fn from_clusters(total_clusters: u32) -> Self {
        if total_clusters < Self::FAT16_MIN_CLUSTERS {
            FatType::Fat12
        } else if total_clusters < Self::FAT32_MIN_CLUSTERS {
            FatType::Fat16
        } else {
            FatType::Fat32
        }
    }

    pub(crate) fn bits_per_fat_entry(self) -> u32 {
        match self {
            FatType::Fat12 => 12,
            FatType::Fat16 => 16,
            FatType::Fat32 => 32,
        }
    }

    pub(crate) fn min_clusters(self) -> u32 {
        match self {
            FatType::Fat12 => 0,
            FatType::Fat16 => Self::FAT16_MIN_CLUSTERS,
            FatType::Fat32 => Self::FAT32_MIN_CLUSTERS,
        }
    }

    pub(crate) fn max_clusters(self) -> u32 {
        match self {
            FatType::Fat12 => Self::FAT16_MIN_CLUSTERS - 1,
            FatType::Fat16 => Self::FAT32_MIN_CLUSTERS - 1,
            FatType::Fat32 => Self::FAT32_MAX_CLUSTERS,
        }
    }
}

/// A FAT volume status flags retrived from the Boot Sector and the allocation table second entry.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct FsStatusFlags {
    pub(crate) dirty: bool,
    pub(crate) io_error: bool,
}

impl FsStatusFlags {
    /// Checks if the volume is marked as dirty.
    ///
    /// Dirty flag means volume has been suddenly ejected from filesystem without unmounting.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// Checks if the volume has the IO Error flag active.
    #[must_use]
    pub fn io_error(&self) -> bool {
        self.io_error
    }

    pub(crate) fn encode(self) -> u8 {
        let mut res = 0_u8;
        if self.dirty {
            res |= 1;
        }
        if self.io_error {
            res |= 2;
        }
        res
    }

    pub(crate) fn decode(flags: u8) -> Self {
        Self {
            dirty: flags & 1 != 0,
            io_error: flags & 2 != 0,
        }
    }
}

/// A sum of `Read` and `Seek` traits.
pub trait ReadSeek: Read + Seek {}
impl<T: IoBase + Read + Seek> ReadSeek for T {}

/// A sum of `Read`, `Write` and `Seek` traits.
pub trait ReadWriteSeek: Read + Write + Seek {}

impl<T: IoBase + Read + Write + Seek> ReadWriteSeek for T {}

/// Highest cluster number that names real data on a volume of `total_clusters`.
///
/// Clusters 0 and 1 are reserved, and `total_cluster counts` data clusters only, so the data clusters are numbered
/// `RESERVED_FAT_ENTRIES..=total_clusters + RESERVED_FAT_ENTRIES - 1`.
pub(crate) const fn max_valid_cluster(total_clusters: u32) -> u32 {
    total_clusters + RESERVED_FAT_ENTRIES - 1
}

#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Clone, Default, Debug)]
struct FsInfoSector {
    free_cluster_count: Option<u32>,
    next_free_cluster: Option<u32>,
    dirty: bool,
}

impl FsInfoSector {
    const LEAD_SIG: u32 = 0x4161_5252;
    const STRUC_SIG: u32 = 0x6141_7272;
    const TRAIL_SIG: u32 = 0xAA55_0000;

    async fn deserialize<R: Read>(rdr: &mut R) -> Result<Self, Error<R::Error>> {
        let lead_sig = rdr.read_u32_le().await?;
        if lead_sig != Self::LEAD_SIG {
            error!("invalid lead_sig in FsInfo sector: {}", lead_sig);
            return Err(Error::CorruptedFileSystem);
        }
        let mut reserved = [0_u8; 480];
        rdr.read_exact(&mut reserved).await?;
        let struc_sig = rdr.read_u32_le().await?;
        if struc_sig != Self::STRUC_SIG {
            error!("invalid struc_sig in FsInfo sector: {}", struc_sig);
            return Err(Error::CorruptedFileSystem);
        }
        let free_cluster_count = match rdr.read_u32_le().await? {
            0xFFFF_FFFF => None,
            // Note: value is validated in FileSystem::new function using values from BPB
            n => Some(n),
        };
        let next_free_cluster = match rdr.read_u32_le().await? {
            0xFFFF_FFFF => None,
            0 | 1 => {
                warn!("invalid next_free_cluster in FsInfo sector (values 0 and 1 are reserved)");
                None
            }
            // Note: other values are validated in FileSystem::new function using values from BPB
            n => Some(n),
        };
        let mut reserved2 = [0_u8; 12];
        rdr.read_exact(&mut reserved2).await?;
        let trail_sig = rdr.read_u32_le().await?;
        if trail_sig != Self::TRAIL_SIG {
            error!("invalid trail_sig in FsInfo sector: {}", trail_sig);
            return Err(Error::CorruptedFileSystem);
        }
        Ok(Self {
            free_cluster_count,
            next_free_cluster,
            dirty: false,
        })
    }

    async fn serialize<W: Write>(&self, wrt: &mut W) -> Result<(), Error<W::Error>> {
        wrt.write_u32_le(Self::LEAD_SIG).await?;
        let reserved = [0_u8; 480];
        wrt.write_all(&reserved).await?;
        wrt.write_u32_le(Self::STRUC_SIG).await?;
        wrt.write_u32_le(self.free_cluster_count.unwrap_or(0xFFFF_FFFF)).await?;
        wrt.write_u32_le(self.next_free_cluster.unwrap_or(0xFFFF_FFFF)).await?;
        let reserved2 = [0_u8; 12];
        wrt.write_all(&reserved2).await?;
        wrt.write_u32_le(Self::TRAIL_SIG).await?;
        wrt.flush().await?;
        Ok(())
    }

    fn validate_and_fix(&mut self, total_clusters: u32) {
        let max_valid_cluster_number = max_valid_cluster(total_clusters);
        if let Some(n) = self.free_cluster_count {
            if n > total_clusters {
                warn!(
                    "invalid free_cluster_count ({}) in fs_info exceeds total cluster count ({})",
                    n, total_clusters
                );
                self.free_cluster_count = None;
            }
        }
        if let Some(n) = self.next_free_cluster {
            if n > max_valid_cluster_number {
                warn!(
                    "invalid free_cluster_count ({}) in fs_info exceeds maximum cluster number ({})",
                    n, max_valid_cluster_number
                );
                self.next_free_cluster = None;
            }
        }
    }

    /// Updates the free cluster count, if it is known. `map_fn` returns `None` when it is not any more, because the
    /// change shows that the count was wrong or because of an error part way through the change.
    fn map_free_clusters(&mut self, map_fn: impl Fn(u32) -> Option<u32>) {
        if let Some(n) = self.free_cluster_count {
            self.free_cluster_count = map_fn(n);
            if self.free_cluster_count.is_none() {
                warn!("free_cluster_count ({}) in fs_info is not right any more", n);
            }
            self.dirty = true;
        }
    }

    fn set_next_free_cluster(&mut self, cluster: u32) {
        self.next_free_cluster = Some(cluster);
        self.dirty = true;
    }

    fn set_free_cluster_count(&mut self, free_cluster_count: u32) {
        self.free_cluster_count = Some(free_cluster_count);
        self.dirty = true;
    }
}

/// A FAT filesystem mount options.
///
/// Options are specified as an argument for `FileSystem::new` method.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Copy, Clone, Debug, Default)]
pub struct FsOptions<TP, OCC> {
    pub(crate) update_accessed_date: bool,
    pub(crate) oem_cp_converter: OCC,
    pub(crate) time_provider: TP,
}

impl FsOptions<DefaultTimeProvider, LossyOemCpConverter> {
    /// Creates a `FsOptions` struct with default options.
    #[must_use]
    pub fn new() -> Self {
        Self {
            update_accessed_date: false,
            oem_cp_converter: LossyOemCpConverter::new(),
            time_provider: DefaultTimeProvider::new(),
        }
    }
}

impl<TP: TimeProvider, OCC: OemCpConverter> FsOptions<TP, OCC> {
    /// If enabled accessed date field in directory entry is updated when reading or writing a file.
    #[must_use]
    pub fn update_accessed_date(mut self, enabled: bool) -> Self {
        self.update_accessed_date = enabled;
        self
    }

    /// Changes default OEM code page encoder-decoder.
    pub fn oem_cp_converter<OCC2: OemCpConverter>(self, oem_cp_converter: OCC2) -> FsOptions<TP, OCC2> {
        FsOptions::<TP, OCC2> {
            update_accessed_date: self.update_accessed_date,
            oem_cp_converter,
            time_provider: self.time_provider,
        }
    }

    /// Changes default time provider.
    pub fn time_provider<TP2: TimeProvider>(self, time_provider: TP2) -> FsOptions<TP2, OCC> {
        FsOptions::<TP2, OCC> {
            update_accessed_date: self.update_accessed_date,
            oem_cp_converter: self.oem_cp_converter,
            time_provider,
        }
    }
}

/// A FAT volume statistics.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct FileSystemStats {
    cluster_size: u32,
    total_clusters: u32,
    free_clusters: u32,
}

impl FileSystemStats {
    /// Cluster size in bytes
    #[must_use]
    pub fn cluster_size(&self) -> u32 {
        self.cluster_size
    }

    /// Number of total clusters in filesystem usable for file allocation
    #[must_use]
    pub fn total_clusters(&self) -> u32 {
        self.total_clusters
    }

    /// Number of free clusters
    #[must_use]
    pub fn free_clusters(&self) -> u32 {
        self.free_clusters
    }
}

/// A FAT filesystem object.
///
/// `FileSystem` struct is representing a state of a mounted FAT volume.
pub struct FileSystem<IO: Read + Write + Seek, TP, OCC> {
    pub(crate) disk: RefCell<IO>,
    pub(crate) options: FsOptions<TP, OCC>,
    fat_type: FatType,
    bpb: BiosParameterBlock,
    first_data_sector: u32,
    root_dir_sectors: u32,
    total_clusters: u32,
    fs_info: RefCell<FsInfoSector>,
    fat_block: RefCell<FatBlock>,
    /// The flags on the disk, or `None` after an error while they were written
    current_status_flags: Cell<Option<FsStatusFlags>>,
    /// Whether an error can have left something for a disk check to repair
    needs_check: Cell<bool>,
}

/// The underlying storage device
///
/// Implement this on the underlying storage device, for example, this could be a file or an in-memory buffer.
pub trait IntoStorage<T: Read + Write + Seek> {
    fn into_storage(self) -> T;
}

impl<T: ReadWriteSeek> IntoStorage<T> for T {
    fn into_storage(self) -> Self {
        self
    }
}

#[cfg(feature = "std")]
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + tokio::io::AsyncSeek + Unpin> IntoStorage<FromTokio<T>> for T {
    fn into_storage(self) -> FromTokio<Self> {
        FromTokio::new(self)
    }
}

impl<IO: ReadWriteSeek, TP, OCC> FileSystem<IO, TP, OCC> {
    /// Creates a new filesystem object instance.
    ///
    /// Supplied `storage` parameter cannot be seeked. If there is a need to read a fragment of disk
    /// image (e.g. partition) library user should wrap the file struct in a struct limiting
    /// access to partition bytes only e.g. `fscommon::StreamSlice`.
    ///
    /// Note: creating multiple filesystem objects with a single underlying storage can
    /// cause a filesystem corruption.
    ///
    /// # Errors
    ///
    /// Errors that can be returned:
    ///
    /// * `Error::CorruptedFileSystem` will be returned if the boot sector and/or the file system information sector
    ///   contains invalid values.
    /// * `Error::Io` will be returned if the provided storage object returned an I/O error.
    ///
    /// # Panics
    ///
    /// Panics in non-optimized build if `storage` position returned by `seek` is not zero.
    pub async fn new<T: IntoStorage<IO>>(storage: T, options: FsOptions<TP, OCC>) -> Result<Self, Error<IO::Error>> {
        // Make sure given image is not seeked
        let mut disk = storage.into_storage();
        trace!("FileSystem::new");
        debug_assert!(disk.seek(SeekFrom::Current(0)).await? == 0);

        // read boot sector
        let bpb = {
            let boot = BootSector::deserialize(&mut disk).await?;
            boot.validate()?;
            boot.bpb
        };

        let root_dir_sectors = bpb.root_dir_sectors();
        let first_data_sector = bpb.first_data_sector();
        let total_clusters = bpb.total_clusters();
        let fat_type = FatType::from_clusters(total_clusters);

        // read FSInfo sector if this is FAT32
        let mut fs_info = if fat_type == FatType::Fat32 {
            disk.seek(SeekFrom::Start(bpb.bytes_from_sectors(bpb.fs_info_sector())))
                .await?;
            FsInfoSector::deserialize(&mut disk).await?
        } else {
            FsInfoSector::default()
        };

        // if dirty flag is set completly ignore free_cluster_count in FSInfo
        if bpb.status_flags().dirty {
            fs_info.free_cluster_count = None;
        }

        // Validate the numbers stored in the free_cluster_count and next_free_cluster are within bounds for volume
        fs_info.validate_and_fix(total_clusters);

        // return FileSystem struct
        let status_flags = bpb.status_flags();
        trace!("FileSystem::new end");
        Ok(Self {
            disk: RefCell::new(disk),
            options,
            fat_type,
            bpb,
            first_data_sector,
            root_dir_sectors,
            total_clusters,
            fs_info: RefCell::new(fs_info),
            fat_block: RefCell::new(FatBlock::default()),
            current_status_flags: Cell::new(Some(status_flags)),
            needs_check: Cell::new(false),
        })
    }

    /// Returns a type of File Allocation Table (FAT) used by this filesystem.
    pub fn fat_type(&self) -> FatType {
        self.fat_type
    }

    /// Returns a volume identifier read from BPB in the Boot Sector.
    pub fn volume_id(&self) -> u32 {
        self.bpb.volume_id
    }

    /// Returns a volume label from BPB in the Boot Sector as byte array slice.
    ///
    /// Label is encoded in the OEM codepage.
    /// Note: This function returns label stored in the BPB block. Use `read_volume_label_from_root_dir_as_bytes` to
    /// read label from the root directory.
    pub fn volume_label_as_bytes(&self) -> &[u8] {
        let full_label_slice = &self.bpb.volume_label;
        let len = full_label_slice
            .iter()
            .rposition(|b| *b != SFN_PADDING)
            .map_or(0, |p| p + 1);
        &full_label_slice[..len]
    }

    fn offset_from_sector(&self, sector: u32) -> u64 {
        self.bpb.bytes_from_sectors(sector)
    }

    /// Whether `cluster` names a data cluster that exists on this volume.
    ///
    /// Clusters 0 and 1 are reserved and the highest usable cluster is `total_clusters + 1`, so anything outside that
    /// range reached us from a corrupt FAT entry or directory entry.
    pub(crate) fn is_valid_cluster(&self, cluster: u32) -> bool {
        (RESERVED_FAT_ENTRIES..=max_valid_cluster(self.total_clusters)).contains(&cluster)
    }

    /// Whether `cluster` names the root directory of this volume.
    ///
    /// On FAT32 the root is an ordinary cluster chain and the BPB gives its first cluster. FAT12 and FAT16 keep the
    /// root in a fixed region outside the data area, which has no cluster number of its own
    pub(crate) fn is_root_dir(&self, cluster: u32) -> bool {
        cluster == self.bpb.root_dir_first_cluster
    }

    fn sector_from_cluster(&self, cluster: u32) -> u32 {
        debug_assert!(self.is_valid_cluster(cluster), "cluster {} is out of range", cluster);
        self.first_data_sector + self.bpb.sectors_from_clusters(cluster - RESERVED_FAT_ENTRIES)
    }

    pub fn cluster_size(&self) -> u32 {
        self.bpb.cluster_size()
    }

    /// Byte offset of the first byte of `cluster`.
    ///
    /// Checks if cluster is valid (see `is_valid_cluster()`), and errors if not.
    ///
    /// # Errors
    ///
    /// Returns `Error::CorruptedFileSystem` for cluster numbers outside the valid range.
    pub(crate) fn offset_from_cluster(&self, cluster: u32) -> Result<u64, Error<IO::Error>> {
        if !self.is_valid_cluster(cluster) {
            error!(
                "cluster {} is outside the volume ({} data clusters); the filesystem is corrupted",
                cluster, self.total_clusters
            );
            return Err(Error::CorruptedFileSystem);
        }
        Ok(self.offset_from_sector(self.sector_from_cluster(cluster)))
    }

    pub(crate) fn bytes_from_clusters(&self, clusters: u32) -> u64 {
        self.bpb.bytes_from_sectors(self.bpb.sectors_from_clusters(clusters))
    }

    pub(crate) fn clusters_from_bytes(&self, bytes: u64) -> u32 {
        self.bpb.clusters_from_bytes(bytes)
    }

    fn fat_slice(&self) -> FatSlice<'_, IO, TP, OCC> {
        FatSlice { fs: self, offset: 0 }
    }

    /// Returns the block that holds this byte of the FAT, after reading it if it is not there yet.
    async fn fat_block(&self, offset: u64) -> Result<RefMut<'_, FatBlock>, Error<IO::Error>> {
        let start = offset - offset % FAT_BLOCK_SIZE as u64;
        if self.fat_block.borrow().start != Some(start) {
            self.flush_fat().await?;
            let mut block = self.fat_block.borrow_mut();
            // It holds a part of both until the read is done, which an error or a dropped future can prevent
            block.start = None;
            let (first_sector, _) = fat_location(&self.bpb);
            let mut disk = self.disk.borrow_mut();
            disk.seek(SeekFrom::Start(self.bpb.bytes_from_sectors(first_sector) + start))
                .await?;
            disk.read_exact(&mut block.data.0).await?;
            block.start = Some(start);
        }
        Ok(self.fat_block.borrow_mut())
    }

    /// Writes the changes to the FAT that are only in memory.
    ///
    /// This must be done before a directory entry that points at a new cluster is written, as the cluster can still be
    /// free in the FAT on the disk. Data can go to such a cluster first: nothing points at it yet.
    pub(crate) async fn flush_fat(&self) -> Result<(), IO::Error> {
        let mut block = self.fat_block.borrow_mut();
        let Some(start) = block.start.filter(|_| block.dirty) else {
            return Ok(());
        };
        let (first_sector, mirrors) = fat_location(&self.bpb);
        let mut disk = self.disk.borrow_mut();
        for i in 0..u32::from(mirrors) {
            let fat = self
                .bpb
                .bytes_from_sectors(first_sector + i * self.bpb.sectors_per_fat());
            disk.seek(SeekFrom::Start(fat + start)).await?;
            disk.write_all(&block.data.0).await?;
        }
        // After an error it stays dirty, so the next time writes every copy again
        block.dirty = false;
        Ok(())
    }

    /// Writes everything that is only in memory, except for FSInfo and the dirty flag, which only `flush` writes.
    pub(crate) async fn flush_disk(&self) -> Result<(), IO::Error> {
        self.flush_fat().await?;
        self.disk.borrow_mut().flush().await
    }

    pub(crate) fn cluster_iter(
        &self,
        cluster: u32,
    ) -> ClusterIterator<impl ReadWriteSeek<Error = Error<IO::Error>> + '_, IO::Error> {
        let disk_slice = self.fat_slice();
        ClusterIterator::new(disk_slice, self.fat_type, cluster)
    }

    pub(crate) async fn truncate_cluster_chain(&self, cluster: u32) -> Result<(), Error<IO::Error>> {
        let freed = self.cluster_iter(cluster).truncate().await;
        self.count_freed_clusters(freed)
    }

    pub(crate) async fn free_cluster_chain(&self, cluster: u32) -> Result<(), Error<IO::Error>> {
        let freed = self.cluster_iter(cluster).free().await;
        self.count_freed_clusters(freed)
    }

    fn count_freed_clusters(&self, freed: Result<u32, Error<IO::Error>>) -> Result<(), Error<IO::Error>> {
        let mut fs_info = self.fs_info.borrow_mut();
        match freed {
            Ok(num_free) => {
                fs_info.map_free_clusters(|n| n.checked_add(num_free).filter(|&n| n <= self.total_clusters));
                Ok(())
            }
            Err(err) => {
                // Some of them can be free by now
                fs_info.map_free_clusters(|_| None);
                Err(err)
            }
        }
    }

    pub(crate) async fn alloc_cluster(&self, prev_cluster: Option<u32>, zero: bool) -> Result<u32, Error<IO::Error>> {
        trace!("alloc_cluster");
        let hint = self.fs_info.borrow().next_free_cluster;
        let cluster = {
            let mut fat = self.fat_slice();
            alloc_cluster(&mut fat, self.fat_type, hint, self.total_clusters).await
        };
        let cluster = {
            let mut fs_info = self.fs_info.borrow_mut();
            match cluster {
                Ok(cluster) => {
                    fs_info.set_next_free_cluster(cluster + 1);
                    fs_info.map_free_clusters(|n| n.checked_sub(1));
                    cluster
                }
                Err(Error::NotEnoughSpace) => return Err(Error::NotEnoughSpace),
                Err(err) => {
                    // It can be allocated in the FAT despite the error
                    fs_info.map_free_clusters(|_| None);
                    return Err(err);
                }
            }
        };
        if zero {
            let offset = self.offset_from_cluster(cluster)?;
            let mut disk = self.disk.borrow_mut();
            disk.seek(SeekFrom::Start(offset)).await?;
            write_zeros(&mut *disk, u64::from(self.cluster_size())).await?;
        }
        // Linked last, so a failure or a power loss before this only leaves the cluster lost. If it was part of a
        // directory before it was zeroed, its stale data would be read as entries.
        if let Some(prev_cluster) = prev_cluster {
            link_cluster(&mut self.fat_slice(), self.fat_type, prev_cluster, cluster).await?;
        }
        Ok(cluster)
    }

    /// Returns status flags for this volume.
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    pub async fn read_status_flags(&self) -> Result<FsStatusFlags, Error<IO::Error>> {
        let bpb_status = self.bpb.status_flags();
        let fat_status = read_fat_flags(&mut self.fat_slice(), self.fat_type).await?;
        Ok(FsStatusFlags {
            dirty: bpb_status.dirty || fat_status.dirty,
            io_error: bpb_status.io_error || fat_status.io_error,
        })
    }

    /// Returns filesystem statistics like number of total and free clusters.
    ///
    /// For FAT32 volumes number of free clusters from the FS Information Sector is returned (may be incorrect).
    /// For other FAT variants number is computed on the first call to this method and cached for later use.
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    pub async fn stats(&self) -> Result<FileSystemStats, Error<IO::Error>> {
        let free_clusters_option = self.fs_info.borrow().free_cluster_count;
        let free_clusters = if let Some(n) = free_clusters_option {
            n
        } else {
            self.recalc_free_clusters().await?
        };
        Ok(FileSystemStats {
            cluster_size: self.cluster_size(),
            total_clusters: self.total_clusters,
            free_clusters,
        })
    }

    /// Forces free clusters recalculation.
    async fn recalc_free_clusters(&self) -> Result<u32, Error<IO::Error>> {
        let mut fat = self.fat_slice();
        let free_cluster_count = count_free_clusters(&mut fat, self.fat_type, self.total_clusters).await?;
        self.fs_info.borrow_mut().set_free_cluster_count(free_cluster_count);
        Ok(free_cluster_count)
    }

    /// Unmounts the filesystem, like [`flush`](Self::flush).
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    pub async fn unmount(self) -> Result<(), Error<IO::Error>> {
        self.flush().await
    }

    /// Flushes any in memory state to the filesystem
    ///
    /// Updates the FS Information Sector if needed and clears
    /// the dirty flag.
    ///
    /// The flag stays set if the volume was dirty when it was mounted, or if a change to it failed with an error since
    /// then, even if it worked when it was repeated. Such an error can leave clusters that belong to no file, which
    /// take up space but damage nothing. Only [`repair`](Self::repair), or a disk check on another system, finds these
    /// and clears the flag.
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    pub async fn flush(&self) -> Result<(), Error<IO::Error>> {
        self.flush_fat().await?;
        self.flush_fs_info().await?;
        // Everything must be on the disk before the flag is cleared, and also if it is not
        self.disk.borrow_mut().flush().await?;
        self.set_dirty_flag(false).await?;
        Ok(())
    }

    /// Passes on the result of a change to the volume, and remembers an error that can have left it half done.
    pub(crate) fn after_change<T>(&self, result: Result<T, Error<IO::Error>>) -> Result<T, Error<IO::Error>> {
        if let Err(Error::Io(_) | Error::UnexpectedEof | Error::CorruptedFileSystem) = result {
            // The volume is marked dirty before anything on it changes, so if it is not, nothing did
            if self.current_status_flags.get().is_some_and(|flags| flags.dirty) {
                self.needs_check.set(true);
            }
        }
        result
    }

    async fn flush_fs_info(&self) -> Result<(), Error<IO::Error>> {
        let mut fs_info = self.fs_info.borrow_mut();
        if self.fat_type == FatType::Fat32 && fs_info.dirty {
            let mut disk = self.disk.borrow_mut();
            let fs_info_sector_offset = self.offset_from_sector(u32::from(self.bpb.fs_info_sector));
            disk.seek(SeekFrom::Start(fs_info_sector_offset)).await?;
            fs_info.serialize(&mut *disk).await?;
            fs_info.dirty = false;
        }
        Ok(())
    }

    pub(crate) async fn set_dirty_flag(&self, dirty: bool) -> Result<(), IO::Error> {
        // Do not overwrite flags read from BPB on mount
        let mut flags = self.bpb.status_flags();
        flags.dirty |= dirty || self.needs_check.get();
        // Check if flags has changed
        if self.current_status_flags.get() == Some(flags) {
            // Nothing to do
            return Ok(());
        }
        let encoded = flags.encode();
        // Note: only one field is written to avoid rewriting entire boot-sector which could be dangerous
        // Compute reserver_1 field offset and write new flags
        let offset = if self.fat_type() == FatType::Fat32 {
            0x041
        } else {
            0x025
        };
        // FAT32 keeps a second copy of the boot sector, with the flag at the same offset within it. Updating only the
        // first leaves the two disagreeing about whether the volume is dirty. `backup_boot_sector` is 0 when there is
        // no second copy, and only FAT32 has one.
        let backup_offset = match self.bpb.backup_boot_sector() {
            0 => None,
            sector if self.fat_type() == FatType::Fat32 => Some(self.offset_from_sector(sector) + offset),
            _ => None,
        };
        // An error from here on can leave either the old or the new flags on the disk
        self.current_status_flags.set(None);
        let mut disk = self.disk.borrow_mut();
        disk.seek(io::SeekFrom::Start(offset)).await?;
        disk.write_u8(encoded).await?;
        if let Some(backup_offset) = backup_offset {
            disk.seek(io::SeekFrom::Start(backup_offset)).await?;
            disk.write_u8(encoded).await?;
        }
        disk.flush().await?;
        self.current_status_flags.set(Some(flags));
        Ok(())
    }

    /// Returns a root directory object allowing for futher penetration of a filesystem structure.
    pub fn root_dir(&self) -> Dir<'_, IO, TP, OCC> {
        trace!("root_dir");
        let root_rdr = {
            match self.fat_type {
                FatType::Fat12 | FatType::Fat16 => DirRawStream::Root(DiskSlice::from_sectors(
                    self.first_data_sector - self.root_dir_sectors,
                    self.root_dir_sectors,
                    1,
                    &self.bpb,
                    FsIoAdapter { fs: self },
                )),
                FatType::Fat32 => DirRawStream::File(File::new(Some(self.bpb.root_dir_first_cluster), None, self)),
            }
        };
        Dir::new(root_rdr, self)
    }
}

impl<IO: ReadWriteSeek, TP, OCC: OemCpConverter> FileSystem<IO, TP, OCC> {
    /// Returns a volume label from BPB in the Boot Sector as `String`.
    ///
    /// Non-ASCII characters are replaced by the replacement character (U+FFFD).
    /// Note: This function returns label stored in the BPB block. Use `read_volume_label_from_root_dir` to read label
    /// from the root directory.
    #[cfg(feature = "alloc")]
    pub fn volume_label(&self) -> String {
        // Decode volume label from OEM codepage
        let volume_label_iter = self.volume_label_as_bytes().iter().copied();
        let char_iter = volume_label_iter.map(|c| self.options.oem_cp_converter.decode(c));
        // Build string from character iterator
        char_iter.collect()
    }
}

impl<IO: ReadWriteSeek, TP: TimeProvider, OCC: OemCpConverter> FileSystem<IO, TP, OCC> {
    /// Returns a volume label from root directory as `String`.
    ///
    /// It finds file with `VOLUME_ID` attribute and returns its short name.
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    #[cfg(feature = "alloc")]
    pub async fn read_volume_label_from_root_dir(&self) -> Result<Option<String>, Error<IO::Error>> {
        // Note: DirEntry::file_short_name() cannot be used because it interprets name as 8.3
        // (adds dot before an extension)
        let volume_label_opt = self.read_volume_label_from_root_dir_as_bytes().await?;
        volume_label_opt.map_or(Ok(None), |volume_label| {
            // Strip label padding
            let len = volume_label
                .iter()
                .rposition(|b| *b != SFN_PADDING)
                .map_or(0, |p| p + 1);
            let label_slice = &volume_label[..len];
            // Decode volume label from OEM codepage
            let volume_label_iter = label_slice.iter().copied();
            let char_iter = volume_label_iter.map(|c| self.options.oem_cp_converter.decode(c));
            // Build string from character iterator
            Ok(Some(char_iter.collect::<String>()))
        })
    }

    /// Returns a volume label from root directory as byte array.
    ///
    /// Label is encoded in the OEM codepage.
    /// It finds file with `VOLUME_ID` attribute and returns its short name.
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    pub async fn read_volume_label_from_root_dir_as_bytes(&self) -> Result<Option<[u8; SFN_SIZE]>, Error<IO::Error>> {
        let entry_opt = self.root_dir().find_volume_entry().await?;
        Ok(entry_opt.map(|e| *e.raw_short_name()))
    }
}

/// `Drop` implementation tries to unmount the filesystem when dropping.
impl<IO: Read + Write + Seek, TP, OCC> Drop for FileSystem<IO, TP, OCC> {
    fn drop(&mut self) {
        if self.current_status_flags.get().map_or(true, |flags| flags.dirty) {
            warn!("Dropping FileSytem without unmount");
        }
    }
}

pub(crate) struct FsIoAdapter<'a, IO: ReadWriteSeek, TP, OCC> {
    fs: &'a FileSystem<IO, TP, OCC>,
}

impl<IO: ReadWriteSeek, TP, OCC> IoBase for FsIoAdapter<'_, IO, TP, OCC> {
    type Error = IO::Error;
}

impl<IO: ReadWriteSeek, TP, OCC> Read for FsIoAdapter<'_, IO, TP, OCC> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.fs.disk.borrow_mut().read(buf).await
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Write for FsIoAdapter<'_, IO, TP, OCC> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if !self.fs.current_status_flags.get().is_some_and(|flags| flags.dirty) {
            // Marked before the volume changes, so a power loss never leaves it changed but marked clean. That moves
            // the disk, so move it back.
            let pos = self.fs.disk.borrow_mut().seek(SeekFrom::Current(0)).await?;
            self.fs.set_dirty_flag(true).await?;
            self.fs.disk.borrow_mut().seek(SeekFrom::Start(pos)).await?;
        }
        self.fs.disk.borrow_mut().write(buf).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.fs.flush_disk().await
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Seek for FsIoAdapter<'_, IO, TP, OCC> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        self.fs.disk.borrow_mut().seek(pos).await
    }
}

// Note: derive cannot be used because of invalid bounds. See: https://github.com/rust-lang/rust/issues/26925
impl<IO: ReadWriteSeek, TP, OCC> Clone for FsIoAdapter<'_, IO, TP, OCC> {
    fn clone(&self) -> Self {
        FsIoAdapter { fs: self.fs }
    }
}

const FAT_BLOCK_SIZE: usize = 512;

/// The block of the FAT that was used last.
///
/// Changes stay here until another block is needed or something else must be written after them. A file that grows then
/// writes each copy of the FAT once for all of the clusters in a block, 128 on FAT32, and not twice for each cluster.
#[derive(Default)]
struct FatBlock {
    data: FatBlockData,
    /// Where it is in the FAT, in bytes, or `None` if `data` is not a block
    start: Option<u64>,
    dirty: bool,
}

/// Aligned for DMA, like the zeros that `write_zeros` writes
#[repr(align(4))]
struct FatBlockData([u8; FAT_BLOCK_SIZE]);

impl Default for FatBlockData {
    fn default() -> Self {
        Self([0; FAT_BLOCK_SIZE])
    }
}

/// The FAT of a mounted volume, by way of its [`FatBlock`]. A write changes every copy.
struct FatSlice<'a, IO: ReadWriteSeek, TP, OCC> {
    fs: &'a FileSystem<IO, TP, OCC>,
    offset: u64,
}

impl<IO: ReadWriteSeek, TP, OCC> FatSlice<'_, IO, TP, OCC> {
    fn size(&self) -> u64 {
        self.fs.bpb.bytes_from_sectors(self.fs.bpb.sectors_per_fat())
    }

    /// How many of `len` bytes from here are in the same block, and where they are in it
    fn range_in_block(&self, len: usize) -> Range<usize> {
        let start = (self.offset % FAT_BLOCK_SIZE as u64) as usize;
        let left = cmp::min(self.size() - self.offset, len as u64) as usize;
        start..cmp::min(start + left, FAT_BLOCK_SIZE)
    }
}

impl<IO: ReadWriteSeek, TP, OCC> IoBase for FatSlice<'_, IO, TP, OCC> {
    type Error = Error<IO::Error>;
}

impl<IO: ReadWriteSeek, TP, OCC> Read for FatSlice<'_, IO, TP, OCC> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let range = self.range_in_block(buf.len());
        if range.is_empty() {
            return Ok(0);
        }
        let len = range.len();
        let block = self.fs.fat_block(self.offset).await?;
        buf[..len].copy_from_slice(&block.data.0[range]);
        self.offset += len as u64;
        Ok(len)
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Write for FatSlice<'_, IO, TP, OCC> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        // Marked before anything can write the block
        self.fs.set_dirty_flag(true).await?;
        let start = self.offset;
        let mut written = 0;
        while written < buf.len() {
            let range = self.range_in_block(buf.len() - written);
            if range.is_empty() {
                // Not `Ok(0)`, which makes `write_all` panic
                return Err(Error::NotEnoughSpace);
            }
            let len = range.len();
            let mut block = self.fs.fat_block(self.offset).await?;
            block.data.0[range].copy_from_slice(&buf[written..written + len]);
            block.dirty = true;
            self.offset += len as u64;
            written += len;
        }
        if start % FAT_BLOCK_SIZE as u64 + written as u64 > FAT_BLOCK_SIZE as u64 {
            // An entry of a FAT12 can begin in one block and end in the next. The first is on the disk by now, and a
            // power loss must not find it there for long without the other half.
            self.fs.flush_fat().await?;
        }
        Ok(written)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(self.fs.flush_disk().await?)
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Seek for FatSlice<'_, IO, TP, OCC> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        self.offset = seek_in_slice(self.offset, self.size(), pos)?;
        Ok(self.offset)
    }
}

/// The first sector of the FAT in use, and how many copies of it there are from there on
fn fat_location(bpb: &BiosParameterBlock) -> (u32, u8) {
    if bpb.mirroring_enabled() {
        (bpb.reserved_sectors(), bpb.fats)
    } else {
        let active_fat = u32::from(bpb.active_fat());
        (bpb.reserved_sectors() + active_fat * bpb.sectors_per_fat(), 1)
    }
}

/// The FAT of a volume that is being formatted, so without a [`FileSystem`]
fn fat_slice<S: ReadWriteSeek, B: BorrowMut<S>>(
    io: B,
    bpb: &BiosParameterBlock,
) -> impl ReadWriteSeek<Error = Error<S::Error>> {
    let (first_sector, mirrors) = fat_location(bpb);
    DiskSlice::from_sectors(first_sector, bpb.sectors_per_fat(), mirrors, bpb, io)
}

pub(crate) struct DiskSlice<B, S = B> {
    begin: u64,
    size: u64,
    offset: u64,
    mirrors: u8,
    inner: B,
    phantom: PhantomData<S>,
}

impl<B: BorrowMut<S>, S: ReadWriteSeek> DiskSlice<B, S> {
    pub(crate) fn new(begin: u64, size: u64, mirrors: u8, inner: B) -> Self {
        Self {
            begin,
            size,
            mirrors,
            inner,
            offset: 0,
            phantom: PhantomData,
        }
    }

    fn from_sectors(first_sector: u32, sector_count: u32, mirrors: u8, bpb: &BiosParameterBlock, inner: B) -> Self {
        Self::new(
            bpb.bytes_from_sectors(first_sector),
            bpb.bytes_from_sectors(sector_count),
            mirrors,
            inner,
        )
    }

    pub(crate) fn abs_pos(&self) -> u64 {
        self.begin + self.offset
    }
}

// Note: derive cannot be used because of invalid bounds. See: https://github.com/rust-lang/rust/issues/26925
impl<B: Clone, S> Clone for DiskSlice<B, S> {
    fn clone(&self) -> Self {
        Self {
            begin: self.begin,
            size: self.size,
            offset: self.offset,
            mirrors: self.mirrors,
            inner: self.inner.clone(),
            // phantom is needed to add type bounds on the storage type
            phantom: PhantomData,
        }
    }
}

impl<B, S: IoBase> IoBase for DiskSlice<B, S> {
    type Error = Error<S::Error>;
}

impl<B: BorrowMut<S>, S: Read + Seek> Read for DiskSlice<B, S> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let offset = self.begin + self.offset;
        let read_size = cmp::min(self.size - self.offset, buf.len() as u64) as usize;
        self.inner.borrow_mut().seek(SeekFrom::Start(offset)).await?;
        let size = self.inner.borrow_mut().read(&mut buf[..read_size]).await?;
        self.offset += size as u64;
        Ok(size)
    }
}

impl<B: BorrowMut<S>, S: Write + Seek> Write for DiskSlice<B, S> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        let offset = self.begin + self.offset;
        let write_size = cmp::min(self.size - self.offset, buf.len() as u64) as usize;
        if write_size == 0 {
            // `Ok(0)` for a non-empty buffer makes `write_all` panic. The slice is full, for example a full FAT12/16
            // root directory.
            if buf.is_empty() {
                return Ok(0);
            }
            return Err(Error::NotEnoughSpace);
        }
        // Write data
        let storage = self.inner.borrow_mut();
        for i in 0..self.mirrors {
            storage.seek(SeekFrom::Start(offset + u64::from(i) * self.size)).await?;
            storage.write_all(&buf[..write_size]).await?;
        }
        self.offset += write_size as u64;
        Ok(write_size)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(self.inner.borrow_mut().flush().await?)
    }
}

impl<B, S: IoBase> Seek for DiskSlice<B, S> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        self.offset = seek_in_slice(self.offset, self.size, pos)?;
        Ok(self.offset)
    }
}

/// Returns the new offset in a slice of `size` bytes.
fn seek_in_slice<E>(offset: u64, size: u64, pos: SeekFrom) -> Result<u64, Error<E>> {
    let new_offset_opt: Option<u64> = match pos {
        SeekFrom::Current(x) => i64::try_from(offset)
            .ok()
            .and_then(|n| n.checked_add(x))
            .and_then(|n| u64::try_from(n).ok()),
        SeekFrom::Start(x) => Some(x),
        SeekFrom::End(o) => i64::try_from(size)
            .ok()
            .and_then(|size| size.checked_add(o))
            .and_then(|n| u64::try_from(n).ok()),
    };
    if let Some(new_offset) = new_offset_opt {
        if new_offset > size {
            error!("Seek beyond the end of the file");
            Err(Error::InvalidInput)
        } else {
            Ok(new_offset)
        }
    } else {
        error!("Invalid seek offset");
        Err(Error::InvalidInput)
    }
}

/// An OEM code page encoder/decoder.
///
/// Provides a custom implementation for a short name encoding/decoding.
/// `OemCpConverter` is specified by the `oem_cp_converter` property in `FsOptions` struct.
pub trait OemCpConverter: Debug {
    fn decode(&self, oem_char: u8) -> char;
    fn encode(&self, uni_char: char) -> Option<u8>;
}

impl<T: OemCpConverter + ?Sized> OemCpConverter for &T {
    fn decode(&self, oem_char: u8) -> char {
        (*self).decode(oem_char)
    }

    fn encode(&self, uni_char: char) -> Option<u8> {
        (*self).encode(uni_char)
    }
}

/// Default implementation of `OemCpConverter` that changes all non-ASCII characters to the replacement character (U+FFFD).
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Debug, Clone, Copy, Default)]
pub struct LossyOemCpConverter {
    _dummy: (),
}

impl LossyOemCpConverter {
    #[must_use]
    pub fn new() -> Self {
        Self { _dummy: () }
    }
}

impl OemCpConverter for LossyOemCpConverter {
    fn decode(&self, oem_char: u8) -> char {
        if oem_char <= 0x7F {
            char::from(oem_char)
        } else {
            '\u{FFFD}'
        }
    }
    fn encode(&self, uni_char: char) -> Option<u8> {
        if uni_char <= '\x7F' {
            Some(uni_char as u8) // safe cast: value is in range [0, 0x7F]
        } else {
            None
        }
    }
}

async fn write_zeros<IO: ReadWriteSeek>(disk: &mut IO, mut len: u64) -> Result<(), IO::Error> {
    // Zero buffer must live in RAM, as consts in flash aren't (necessarily) compatible with DMA, and may cause an
    // underlying sdio peripheral to error if we pass a flash addresss directly.
    #[repr(align(4))]
    struct ZeroBuf([u8; 512]);
    let zeros = ZeroBuf([0_u8; 512]);
    while len > 0 {
        let write_size = cmp::min(len, zeros.0.len() as u64) as usize;
        disk.write_all(&zeros.0[..write_size]).await?;
        len -= write_size as u64;
    }
    Ok(())
}

async fn write_zeros_until_end_of_sector<IO: ReadWriteSeek>(
    disk: &mut IO,
    bytes_per_sector: u16,
) -> Result<(), IO::Error> {
    let pos = disk.seek(SeekFrom::Current(0)).await?;
    let total_bytes_to_write = u64::from(bytes_per_sector) - (pos % u64::from(bytes_per_sector));
    if total_bytes_to_write != u64::from(bytes_per_sector) {
        write_zeros(disk, total_bytes_to_write).await?;
    }
    Ok(())
}

/// A FAT filesystem formatting options
///
/// This struct implements a builder pattern.
/// Options are specified as an argument for `format_volume` function.
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Default, Debug, Clone)]
pub struct FormatVolumeOptions {
    pub(crate) bytes_per_sector: Option<u16>,
    pub(crate) total_sectors: Option<u32>,
    pub(crate) bytes_per_cluster: Option<u32>,
    pub(crate) fat_type: Option<FatType>,
    pub(crate) max_root_dir_entries: Option<u16>,
    pub(crate) fats: Option<u8>,
    pub(crate) media: Option<u8>,
    pub(crate) sectors_per_track: Option<u16>,
    pub(crate) heads: Option<u16>,
    pub(crate) drive_num: Option<u8>,
    pub(crate) volume_id: Option<u32>,
    pub(crate) volume_label: Option<[u8; SFN_SIZE]>,
}

impl FormatVolumeOptions {
    /// Create options struct for `format_volume` function
    ///
    /// Allows to overwrite many filesystem parameters.
    /// In normal use-case defaults should suffice.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set size of cluster in bytes (must be dividable by sector size)
    ///
    /// Cluster size must be a power of two and be greater or equal to sector size.
    /// If option is not specified optimal cluster size is selected based on partition size and
    /// optionally FAT type override (if specified using `fat_type` method).
    ///
    /// # Panics
    ///
    /// Panics if `bytes_per_cluster` is not a power of two or is lower than `512`.
    #[must_use]
    pub fn bytes_per_cluster(mut self, bytes_per_cluster: u32) -> Self {
        assert!(
            bytes_per_cluster.count_ones() == 1 && bytes_per_cluster >= 512,
            "Invalid bytes_per_cluster"
        );
        self.bytes_per_cluster = Some(bytes_per_cluster);
        self
    }

    /// Set File Allocation Table type
    ///
    /// Option allows to override File Allocation Table (FAT) entry size.
    /// It is unrecommended to set this option unless you know what you are doing.
    /// Note: FAT type is determined from total number of clusters. Changing this option can cause formatting to fail
    /// if the volume cannot be divided into proper number of clusters for selected FAT type.
    #[must_use]
    pub fn fat_type(mut self, fat_type: FatType) -> Self {
        self.fat_type = Some(fat_type);
        self
    }

    /// Set sector size in bytes
    ///
    /// Sector size must be a power of two and be in range 512 - 4096.
    /// Default is `512`.
    ///
    /// # Panics
    ///
    /// Panics if `bytes_per_sector` is not a power of two or is lower than `512`.
    #[must_use]
    pub fn bytes_per_sector(mut self, bytes_per_sector: u16) -> Self {
        assert!(
            bytes_per_sector.count_ones() == 1 && bytes_per_sector >= 512,
            "Invalid bytes_per_sector"
        );
        self.bytes_per_sector = Some(bytes_per_sector);
        self
    }

    /// Set total number of sectors
    ///
    /// If option is not specified total number of sectors is calculated as storage device size divided by sector size.
    #[must_use]
    pub fn total_sectors(mut self, total_sectors: u32) -> Self {
        self.total_sectors = Some(total_sectors);
        self
    }

    /// Set maximal numer of entries in root directory for FAT12/FAT16 volumes
    ///
    /// Total root directory size should be dividable by sectors size so keep it a multiple of 16 (for default sector
    /// size).
    /// Note: this limit is not used on FAT32 volumes.
    /// Default is `512`.
    #[must_use]
    pub fn max_root_dir_entries(mut self, max_root_dir_entries: u16) -> Self {
        self.max_root_dir_entries = Some(max_root_dir_entries);
        self
    }

    /// Set number of File Allocation Tables
    ///
    /// The only allowed values are `1` and `2`. If value `2` is used the FAT is mirrored.
    /// Default is `2`.
    ///
    /// # Panics
    ///
    /// Panics if `fats` is outside of the range [1, 2].
    #[must_use]
    pub fn fats(mut self, fats: u8) -> Self {
        assert!((1..=2).contains(&fats), "Invalid number of FATs");
        self.fats = Some(fats);
        self
    }

    /// Set media field for Bios Parameters Block
    ///
    /// Default is `0xF8`.
    #[must_use]
    pub fn media(mut self, media: u8) -> Self {
        self.media = Some(media);
        self
    }

    /// Set number of physical sectors per track for Bios Parameters Block (INT 13h CHS geometry)
    ///
    /// Default is `0x20`.
    #[must_use]
    pub fn sectors_per_track(mut self, sectors_per_track: u16) -> Self {
        self.sectors_per_track = Some(sectors_per_track);
        self
    }

    /// Set number of heads for Bios Parameters Block (INT 13h CHS geometry)
    ///
    /// Default is `0x40`.
    #[must_use]
    pub fn heads(mut self, heads: u16) -> Self {
        self.heads = Some(heads);
        self
    }

    /// Set drive number for Bios Parameters Block
    ///
    /// Default is `0` for FAT12, `0x80` for FAT16/FAT32.
    #[must_use]
    pub fn drive_num(mut self, drive_num: u8) -> Self {
        self.drive_num = Some(drive_num);
        self
    }

    /// Set volume ID for Bios Parameters Block
    ///
    /// Default is `0x12345678`.
    #[must_use]
    pub fn volume_id(mut self, volume_id: u32) -> Self {
        self.volume_id = Some(volume_id);
        self
    }

    /// Set volume label
    ///
    /// Default is empty label.
    #[must_use]
    pub fn volume_label(mut self, volume_label: [u8; SFN_SIZE]) -> Self {
        self.volume_label = Some(volume_label);
        self
    }
}

/// Create FAT filesystem on a disk or partition (format a volume)
///
/// Warning: this function overrides internal FAT filesystem structures and causes a loss of all data on provided
/// partition. Please use it with caution.
/// Only quick formatting is supported. To achieve a full format zero entire partition before calling this function.
/// Supplied `storage` parameter cannot be seeked (internal pointer must be on position 0).
/// To format a fragment of a disk image (e.g. partition) library user should wrap the file struct in a struct
/// limiting access to partition bytes only e.g. `fscommon::StreamSlice`.
///
/// # Errors
///
/// Errors that can be returned:
///
/// * `Error::InvalidInput` will be returned if `options` describes an invalid file system that cannot be created.
///   Possible reason can be requesting a fat type that is not compatible with the total number of clusters or
///   formatting a too big storage. If sectors/clusters related options in `options` structure were left set to
///   defaults this error is very unlikely to happen.
/// * `Error::Io` will be returned if the provided storage object returned an I/O error.
///
/// # Panics
///
/// Panics in non-optimized build if `storage` position returned by `seek` is not zero.
#[allow(clippy::needless_pass_by_value)]
pub async fn format_volume<S: ReadWriteSeek>(
    storage: &mut S,
    options: FormatVolumeOptions,
) -> Result<(), Error<S::Error>> {
    trace!("format_volume");
    debug_assert!(storage.seek(SeekFrom::Current(0)).await? == 0);

    let bytes_per_sector = options.bytes_per_sector.unwrap_or(512);
    let total_sectors = if let Some(total_sectors) = options.total_sectors {
        total_sectors
    } else {
        let total_bytes: u64 = storage.seek(SeekFrom::End(0)).await?;
        let total_sectors_64 = total_bytes / u64::from(bytes_per_sector);
        storage.seek(SeekFrom::Start(0)).await?;
        if total_sectors_64 > u64::from(u32::MAX) {
            error!("Volume has too many sectors: {}", total_sectors_64);
            return Err(Error::InvalidInput);
        }
        total_sectors_64 as u32 // safe case: possible overflow is handled above
    };

    // Create boot sector, validate and write to storage device
    let (boot, fat_type) = format_boot_sector(&options, total_sectors, bytes_per_sector)?;
    if boot.validate::<S::Error>().is_err() {
        return Err(Error::InvalidInput);
    }
    let bpb = &boot.bpb;
    let bytes_per_sector = bpb.bytes_per_sector;
    // The boot sector makes this a volume, so it is written last. Until then there must not be one, as an interruption
    // would leave a volume with whatever was on the storage before as its FAT and root directory.
    write_zeros(storage, u64::from(bytes_per_sector)).await?;
    storage.flush().await?;

    if bpb.is_fat32() {
        // FSInfo sector
        let fs_info_sector = FsInfoSector {
            free_cluster_count: None,
            next_free_cluster: None,
            dirty: false,
        };
        storage
            .seek(SeekFrom::Start(bpb.bytes_from_sectors(bpb.fs_info_sector())))
            .await?;
        fs_info_sector.serialize(storage).await?;
        write_zeros_until_end_of_sector(storage, bytes_per_sector).await?;
    }

    // format File Allocation Table
    let reserved_sectors = bpb.reserved_sectors();
    let fat_pos = bpb.bytes_from_sectors(reserved_sectors);
    let sectors_per_all_fats = bpb.sectors_per_all_fats();
    storage.seek(SeekFrom::Start(fat_pos)).await?;
    write_zeros(storage, bpb.bytes_from_sectors(sectors_per_all_fats)).await?;
    {
        let mut fat_slice = fat_slice::<S, &mut S>(storage, bpb);
        let sectors_per_fat = bpb.sectors_per_fat();
        let bytes_per_fat = bpb.bytes_from_sectors(sectors_per_fat);
        format_fat(&mut fat_slice, fat_type, bpb.media, bytes_per_fat, bpb.total_clusters()).await?;
    }

    // init root directory - zero root directory region for FAT12/16 and alloc first root directory cluster for FAT32
    let root_dir_first_sector = reserved_sectors + sectors_per_all_fats;
    let root_dir_sectors = bpb.root_dir_sectors();
    let root_dir_pos = bpb.bytes_from_sectors(root_dir_first_sector);
    storage.seek(SeekFrom::Start(root_dir_pos)).await?;
    write_zeros(storage, bpb.bytes_from_sectors(root_dir_sectors)).await?;
    if fat_type == FatType::Fat32 {
        let root_dir_first_cluster = {
            let mut fat_slice = fat_slice::<S, &mut S>(storage, bpb);
            alloc_cluster(&mut fat_slice, fat_type, None, 1).await?
        };
        assert!(root_dir_first_cluster == bpb.root_dir_first_cluster);
        let first_data_sector = reserved_sectors + sectors_per_all_fats + root_dir_sectors;
        let data_sectors_before_root_dir = bpb.sectors_from_clusters(root_dir_first_cluster - RESERVED_FAT_ENTRIES);
        let fat32_root_dir_first_sector = first_data_sector + data_sectors_before_root_dir;
        let fat32_root_dir_pos = bpb.bytes_from_sectors(fat32_root_dir_first_sector);
        storage.seek(SeekFrom::Start(fat32_root_dir_pos)).await?;
        write_zeros(storage, u64::from(bpb.cluster_size())).await?;
    }

    // Create volume label directory entry if volume label is specified in options
    if let Some(volume_label) = options.volume_label {
        storage.seek(SeekFrom::Start(root_dir_pos)).await?;
        let volume_entry = DirFileEntryData::new(volume_label, FileAttributes::VOLUME_ID);
        volume_entry.serialize(storage).await?;
    }
    storage.flush().await?;

    if bpb.is_fat32() {
        // backup boot sector
        storage
            .seek(SeekFrom::Start(bpb.bytes_from_sectors(bpb.backup_boot_sector())))
            .await?;
        boot.serialize(storage).await?;
        write_zeros_until_end_of_sector(storage, bytes_per_sector).await?;
    }
    storage.seek(SeekFrom::Start(0)).await?;
    boot.serialize(storage).await?;
    // Make sure entire logical sector is updated (serialize method always writes 512 bytes)
    write_zeros_until_end_of_sector(storage, bytes_per_sector).await?;

    storage.flush().await?;
    storage.seek(SeekFrom::Start(0)).await?;
    trace!("format_volume end");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ops::Range;
    use std::rc::Rc;
    use std::vec::Vec;

    use embedded_io_async::{ErrorKind, ErrorType};

    use super::*;
    use crate::LossyOemCpConverter;

    const CLUSTER: usize = 2048;

    /// A volume in memory that outlives each `FileSystem` mounted on it, as a disk outlives a power
    /// loss, and records where each write lands
    #[derive(Clone)]
    struct Disk {
        bytes: Rc<RefCell<Vec<u8>>>,
        writes: Rc<RefCell<Vec<u64>>>,
        pos: u64,
    }

    impl ErrorType for Disk {
        type Error = ErrorKind;
    }

    impl Read for Disk {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            let bytes = self.bytes.borrow();
            let start = (self.pos as usize).min(bytes.len());
            let n = buf.len().min(bytes.len() - start);
            buf[..n].copy_from_slice(&bytes[start..start + n]);
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Write for Disk {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            let start = self.pos as usize;
            RefCell::borrow_mut(&self.bytes)
                .get_mut(start..start + buf.len())
                .ok_or(ErrorKind::WriteZero)?
                .copy_from_slice(buf);
            RefCell::borrow_mut(&self.writes).push(self.pos);
            self.pos += buf.len() as u64;
            Ok(buf.len())
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            Ok(())
        }
    }

    impl Seek for Disk {
        async fn seek(&mut self, pos: SeekFrom) -> Result<u64, ErrorKind> {
            let len = self.bytes.borrow().len() as i64;
            let pos = match pos {
                SeekFrom::Start(n) => n as i64,
                SeekFrom::End(n) => len + n,
                SeekFrom::Current(n) => self.pos as i64 + n,
            };
            self.pos = u64::try_from(pos).map_err(|_| ErrorKind::InvalidInput)?;
            Ok(self.pos)
        }
    }

    type TestFs = FileSystem<Disk, DefaultTimeProvider, LossyOemCpConverter>;

    /// An empty FAT16 volume of 16 MiB
    async fn formatted() -> Disk {
        formatted_as(FatType::Fat16, 16 << 20).await
    }

    async fn formatted_as(fat_type: FatType, len: usize) -> Disk {
        let mut disk = Disk {
            bytes: Rc::new(RefCell::new(vec![0; len])),
            writes: Rc::default(),
            pos: 0,
        };
        let options = FormatVolumeOptions::new()
            .bytes_per_cluster(CLUSTER as u32)
            .fat_type(fat_type);
        format_volume(&mut disk, options).await.unwrap();

        disk
    }

    /// Mounts the volume as a boot does, reading everything from the disk
    async fn mount(disk: &Disk) -> TestFs {
        let mut disk = disk.clone();
        disk.pos = 0;

        FileSystem::new(disk, FsOptions::new()).await.unwrap()
    }

    /// Free clusters, counted from the FAT on the disk
    async fn free_clusters(disk: &Disk) -> u32 {
        mount(disk).await.stats().await.unwrap().free_clusters()
    }

    /// Where the FATs are on the disk, and the root directory after them
    fn regions(fs: &TestFs) -> (Range<u64>, Range<u64>) {
        let bpb = &fs.bpb;
        let fats_start = bpb.bytes_from_sectors(bpb.reserved_sectors());
        let fats_end = bpb.bytes_from_sectors(bpb.reserved_sectors() + bpb.sectors_per_all_fats());

        (fats_start..fats_end, fats_end..bpb.bytes_from_sectors(bpb.first_data_sector()))
    }

    /// A file of `clusters` clusters in the root directory, saved
    async fn file_of(disk: &Disk, name: &str, clusters: usize) {
        let fs = mount(disk).await;
        let mut file = fs.root_dir().create_file(name).await.unwrap();
        file.write_all(&vec![0xA5; clusters * CLUSTER]).await.unwrap();
        file.flush().await.unwrap();
    }

    /// Whether every write to the root directory in `writes` comes before any to the FATs, and
    /// there's at least one of each
    fn directory_before_fat(fs: &TestFs, writes: &[u64]) -> bool {
        let (fats, root) = regions(fs);
        let first_fat = writes.iter().position(|at| fats.contains(at));
        let last_dir = writes.iter().rposition(|at| root.contains(at));

        matches!((last_dir, first_fat), (Some(dir), Some(fat)) if dir < fat)
    }

    #[tokio::test]
    async fn a_long_write_changes_the_fat_a_few_times() {
        let disk = formatted().await;
        let fs = mount(&disk).await;
        let mut file = fs.root_dir().create_file("a.bin").await.unwrap();
        RefCell::borrow_mut(&disk.writes).clear();
        file.write_all(&[0xA5; 100 * CLUSTER]).await.unwrap();
        file.flush().await.unwrap();

        let (fats, _) = regions(&fs);
        let fat_writes = disk.writes.borrow().iter().filter(|at| fats.contains(at)).count();
        // Both copies, for the first cluster, which the entry needs, and then for all of the others
        assert_eq!(fat_writes, 4);
    }

    #[tokio::test]
    async fn create_dir_allocates_the_cluster_before_the_entry_points_at_it() {
        let disk = formatted().await;
        let fs = mount(&disk).await;
        RefCell::borrow_mut(&disk.writes).clear();
        fs.root_dir().create_dir("dir").await.unwrap();

        let (fats, root) = regions(&fs);
        let writes = disk.writes.borrow();
        let last_fat = writes.iter().rposition(|at| fats.contains(at)).expect("a new cluster");
        let first_dir = writes.iter().position(|at| root.contains(at)).expect("a new entry");
        assert!(last_fat < first_dir);
    }

    /// A file that is still open can have clusters that are not in the FAT on the disk yet.
    #[tokio::test]
    async fn flush_saves_the_fat() {
        let disk = formatted().await;
        let free = free_clusters(&disk).await;
        let fs = mount(&disk).await;
        let mut file = fs.root_dir().create_file("a.bin").await.unwrap();
        file.write_all(&[0xA5; 10 * CLUSTER]).await.unwrap();

        fs.flush().await.unwrap();
        let free_on_disk = free_clusters(&disk).await;
        file.flush().await.unwrap();
        assert_eq!(free_on_disk, free - 10);
    }

    /// The entry of cluster 341 on FAT12 has its first 4 bits in one block and the other 8 in the next.
    #[tokio::test]
    async fn an_entry_in_two_blocks_is_saved_whole() {
        const LAST: usize = 341;
        let disk = formatted_as(FatType::Fat12, 4 << 20).await;
        let free = free_clusters(&disk).await;
        // From cluster 2 to the one with the split entry
        file_of(&disk, "a.bin", LAST - 1).await;
        {
            let fs = mount(&disk).await;
            let mut file = fs.root_dir().open_file("a.bin").await.unwrap();
            file.seek(SeekFrom::End(0)).await.unwrap();
            RefCell::borrow_mut(&disk.writes).clear();
            file.write_all(&[0xA5; CLUSTER]).await.unwrap();
            // The power goes before it is flushed
            core::mem::forget(file);
        }

        // Half of the link to the new cluster would point somewhere else
        mount(&disk).await.root_dir().remove("a.bin").await.unwrap();
        assert_eq!(free_clusters(&disk).await, free);
    }

    #[tokio::test]
    async fn removing_a_file_dropped_unflushed_frees_its_clusters() {
        let disk = formatted().await;
        let free = free_clusters(&disk).await;

        {
            let fs = mount(&disk).await;
            let mut file = fs.root_dir().create_file("dump.bin").await.unwrap();
            file.write_all(&[0xA5; 3 * CLUSTER]).await.unwrap();
            // Never flushed, then the power goes. Forgotten rather than dropped, as dropping it panics
            // with the `dirty-file-panic` feature
            core::mem::forget(file);
        }

        mount(&disk).await.root_dir().remove("dump.bin").await.unwrap();

        assert_eq!(free_clusters(&disk).await, free);
    }

    #[tokio::test]
    async fn remove_marks_the_entry_deleted_before_freeing_its_clusters() {
        let disk = formatted().await;
        let free = free_clusters(&disk).await;
        file_of(&disk, "a.bin", 2).await;

        let fs = mount(&disk).await;
        RefCell::borrow_mut(&disk.writes).clear();
        fs.root_dir().remove("a.bin").await.unwrap();

        assert!(directory_before_fat(&fs, &disk.writes.borrow()));
        assert_eq!(free_clusters(&disk).await, free);
    }

    #[tokio::test]
    async fn truncate_saves_the_entry_before_freeing_clusters() {
        let disk = formatted().await;
        let free = free_clusters(&disk).await;
        file_of(&disk, "a.bin", 3).await;

        let fs = mount(&disk).await;
        let mut file = fs.root_dir().open_file("a.bin").await.unwrap();
        file.seek(SeekFrom::Start(CLUSTER as u64 + 1)).await.unwrap();
        RefCell::borrow_mut(&disk.writes).clear();
        file.truncate().await.unwrap();
        assert!(directory_before_fat(&fs, &disk.writes.borrow()));

        file.seek(SeekFrom::Start(0)).await.unwrap();
        RefCell::borrow_mut(&disk.writes).clear();
        file.truncate().await.unwrap();
        assert!(directory_before_fat(&fs, &disk.writes.borrow()));
        drop(file);

        let fs = mount(&disk).await;
        let entry = fs.root_dir().open_meta("a.bin").await.unwrap();
        assert_eq!((entry.first_cluster(), entry.len()), (None, 0));
        assert_eq!(free_clusters(&disk).await, free);
    }
}
