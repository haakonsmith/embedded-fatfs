//! A filesystem on an SD card, with a fault in each SPI transfer.
//!
//! This is the whole way from a file to the bus: `FileSystem`, `StreamSlice`, `BufStream`, `SdSpi`, and a card.

mod fake_card;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use aligned::A4;
use block_device_adapters::{BufStream, StreamSlice};
use embedded_fatfs::{
    Error, FormatVolumeOptions, FsOptions, LossyOemCpConverter, NullTimeProvider,
};
use embedded_io_async::{ErrorType, Read, Write};
use sdspi::SdSpi;

use fake_card::{block_on, Bus, Card, Delay, Fault, Spi, BLOCK, BLOCKS};

type Disk = StreamSlice<BufStream<SdSpi<Spi, Delay, A4>, BLOCK>>;
type FileSystem = embedded_fatfs::FileSystem<Disk, NullTimeProvider, LossyOemCpConverter>;
type Blocks = BTreeMap<u32, [u8; BLOCK]>;

/// Blocks before and after the partition
const OUTSIDE: u32 = 8;

const OLD: &[u8] = &[0x4F; 1500];

async fn open(bus: &Rc<RefCell<Bus>>) -> Disk {
    let mut card = SdSpi::new(Spi(Rc::clone(bus)), Delay::new(bus));
    card.init().await.unwrap();
    let start = u64::from(OUTSIDE) * BLOCK as u64;
    let end = u64::from(BLOCKS - OUTSIDE) * BLOCK as u64;
    StreamSlice::new(BufStream::new(card), start, end)
        .await
        .unwrap()
}

async fn mount(bus: &Rc<RefCell<Bus>>) -> FileSystem {
    let options = FsOptions::new().time_provider(NullTimeProvider::new());
    FileSystem::new(open(bus).await, options).await.unwrap()
}

/// A card that had other data on it, then was formatted and given two files
async fn blocks() -> Blocks {
    let bus = Bus::new(Card::new(
        (0..BLOCKS).map(|block| (block, [0x41; BLOCK])).collect(),
    ));
    let options = FormatVolumeOptions::new().bytes_per_cluster(BLOCK as u32);
    embedded_fatfs::format_volume(&mut open(&bus).await, options)
        .await
        .unwrap();
    let fs = mount(&bus).await;
    for path in ["old.txt", "replaced.txt"] {
        let mut file = fs.root_dir().create_file(path).await.unwrap();
        file.write_all(OLD).await.unwrap();
        file.flush().await.unwrap();
    }
    fs.unmount().await.unwrap();
    let blocks = bus.borrow().card.blocks.clone();
    blocks
}

fn new_content() -> Vec<u8> {
    (0..3000_u32).map(|i| (i * 7 + i / 256) as u8).collect()
}

/// Replaces one file and makes another one, with writes of several blocks at once among them.
async fn change(fs: &FileSystem) -> Result<(), Error<<Disk as ErrorType>::Error>> {
    let root = fs.root_dir();
    for path in ["replaced.txt", "directory/a new file.txt"] {
        if path.starts_with("directory") {
            root.create_dir("directory").await?;
        }
        let mut file = root.create_file(path).await?;
        let result = async {
            file.truncate().await?;
            file.write_all(&new_content()).await?;
            file.flush().await
        }
        .await;
        if result.is_err() {
            std::mem::forget(file);
            return result;
        }
    }
    fs.flush().await
}

async fn read(fs: &FileSystem, path: &str) -> Vec<u8> {
    let mut file = fs.root_dir().open_file(path).await.unwrap();
    let mut content = vec![0; file.size().unwrap() as usize];
    file.read_exact(&mut content).await.unwrap();
    content
}

async fn check(blocks: &Blocks, what: &str, done: bool) {
    for block in (0..OUTSIDE).chain(BLOCKS - OUTSIDE..BLOCKS) {
        assert!(
            blocks[&block] == [0x41; BLOCK],
            "{what}: block {block} outside the partition"
        );
    }
    let fs = mount(&Bus::new(Card::new(blocks.clone()))).await;
    assert!(
        read(&fs, "old.txt").await == OLD,
        "{what}: a file that was not written"
    );
    let replaced = read(&fs, "replaced.txt").await;
    if done {
        assert!(replaced == new_content(), "{what}: the replaced file");
        assert!(
            read(&fs, "directory/a new file.txt").await == new_content(),
            "{what}: the new file"
        );
    } else {
        let new = new_content();
        let known = (0..replaced.len())
            .all(|i| OLD.get(i) == Some(&replaced[i]) || new.get(i) == Some(&replaced[i]));
        assert!(
            known,
            "{what}: bytes in the replaced file that were never in it"
        );
    }
}

#[test]
fn a_transfer_fails() {
    block_on(async {
        let blocks = blocks().await;
        let start = || async {
            let bus = Bus::new(Card::new(blocks.clone()));
            let fs = mount(&bus).await;
            bus.borrow_mut().start(None, None);
            (bus, fs)
        };
        let (bus, fs) = start().await;
        change(&fs).await.unwrap();
        check(&bus.borrow().card.blocks, "no fault", true).await;
        let transfers = bus.borrow().transfers;

        for n in 0..transfers {
            for eighths in [0, 4, 8] {
                let what = format!("transfer {n} of {transfers}, {eighths} eighths done");
                let (bus, fs) = start().await;
                bus.borrow_mut()
                    .start(Some(Fault::Transfer { n, eighths }), None);
                let result = change(&fs).await;
                let blocks = bus.borrow().card.blocks.clone();
                check(&blocks, &what, result.is_ok()).await;

                bus.borrow_mut().reconnect();
                if result.is_err() {
                    change(&fs)
                        .await
                        .unwrap_or_else(|err| panic!("{what}: again: {err:?}"));
                }
                fs.unmount().await.unwrap();
                let blocks = bus.borrow().card.blocks.clone();
                check(&blocks, &what, true).await;
            }
        }
    });
}
