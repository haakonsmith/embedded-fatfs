//! A disk in memory that fails a chosen call.
//!
//! [`Medium`] holds the data and decides which call fails. [`FaultyCard`] gives access to it in blocks, as an SD card
//! does, and [`FaultyStream`] in bytes. The volume they hold is never copied: a medium only keeps the blocks that
//! changed, so a test can afford a new one for every call there is to fail.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use aligned::{Aligned, A4};
use block_device_driver::BlockDevice;
use embedded_io_async::{ErrorKind, ErrorType, Read, Seek, SeekFrom, Write};

pub const BLOCK: usize = 512;

/// What a failed call does before it returns an error
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Nothing. A read can still leave rubbish in the buffer.
    Nothing,
    /// The first half of the blocks to write are written
    Half,
    /// Everything is written, and only the confirmation is lost
    Everything,
    /// Nothing, and each later call fails too until [`Medium::reconnect`], as if the card was pulled out
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Read,
    /// With how many bytes
    Write(usize),
    /// A flush, a seek, or a question about the size
    Other,
}

impl Call {
    /// Each fault that is different for this call
    pub fn faults(self) -> &'static [Fault] {
        match self {
            Self::Write(len) if len > BLOCK => &[Fault::Nothing, Fault::Half, Fault::Everything, Fault::Gone],
            Self::Write(_) => &[Fault::Nothing, Fault::Everything, Fault::Gone],
            Self::Read | Self::Other => &[Fault::Nothing, Fault::Gone],
        }
    }
}

/// The blocks of a disk that are not what they were at first, by number
pub type Changes = BTreeMap<usize, [u8; BLOCK]>;

pub struct Medium {
    original: Rc<Vec<u8>>,
    changes: Changes,
    calls: Vec<Call>,
    fault: Option<(usize, Fault)>,
}

impl Medium {
    pub fn new(original: &Rc<Vec<u8>>) -> Rc<RefCell<Self>> {
        Self::with_changes(original, Changes::new())
    }

    pub fn with_changes(original: &Rc<Vec<u8>>, changes: Changes) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            original: Rc::clone(original),
            changes,
            calls: Vec::new(),
            fault: None,
        }))
    }

    /// Forgets the calls so far, and makes call number `n` from here on fail.
    pub fn fail_call(&mut self, n: usize, fault: Fault) {
        self.calls.clear();
        self.fault = Some((n, fault));
    }

    /// Forgets the calls so far.
    pub fn forget_calls(&mut self) {
        self.calls.clear();
    }

    pub fn reconnect(&mut self) {
        self.fault = None;
    }

    pub fn calls(&self) -> &[Call] {
        &self.calls
    }

    pub fn changes(&self) -> &Changes {
        &self.changes
    }

    /// Counts a call, and returns the fault that it meets.
    fn call(&mut self, call: Call) -> Option<Fault> {
        let n = self.calls.len();
        self.calls.push(call);
        self.fault
            .filter(|&(at, fault)| n == at || (n > at && fault == Fault::Gone))
            .map(|(_, fault)| fault)
    }

    fn other(&mut self) -> Result<(), ErrorKind> {
        match self.call(Call::Other) {
            None => Ok(()),
            Some(_) => Err(ErrorKind::Other),
        }
    }

    fn read(&mut self, at: usize, buf: &mut [u8]) -> Result<(), ErrorKind> {
        if self.call(Call::Read).is_some() {
            buf.fill(0xEE);
            return Err(ErrorKind::Other);
        }
        let mut done = 0;
        while done < buf.len() {
            let (block, offset) = ((at + done) / BLOCK, (at + done) % BLOCK);
            let len = (BLOCK - offset).min(buf.len() - done);
            let stored = match self.changes.get(&block) {
                Some(changed) => &changed[..],
                None => &self.original[block * BLOCK..][..BLOCK],
            };
            buf[done..done + len].copy_from_slice(&stored[offset..offset + len]);
            done += len;
        }
        Ok(())
    }

    fn write(&mut self, at: usize, buf: &[u8]) -> Result<(), ErrorKind> {
        let fault = self.call(Call::Write(buf.len()));
        let len = match fault {
            None | Some(Fault::Everything) => buf.len(),
            Some(Fault::Half) => buf.len() / BLOCK / 2 * BLOCK,
            Some(Fault::Nothing | Fault::Gone) => 0,
        };
        let mut done = 0;
        while done < len {
            let (block, offset) = ((at + done) / BLOCK, (at + done) % BLOCK);
            let n = (BLOCK - offset).min(len - done);
            let original = &self.original[block * BLOCK..][..BLOCK];
            let stored = self
                .changes
                .entry(block)
                .or_insert_with(|| original.try_into().unwrap());
            stored[offset..offset + n].copy_from_slice(&buf[done..done + n]);
            if stored[..] == *original {
                self.changes.remove(&block);
            }
            done += n;
        }
        fault.map_or(Ok(()), |_| Err(ErrorKind::Other))
    }
}

/// The medium as the only partition of a card, with blocks before and after it that nothing must touch
pub struct FaultyCard(pub Rc<RefCell<Medium>>);

impl FaultyCard {
    const BLOCKS_BEFORE: usize = 3;

    /// Where the partition is, in bytes
    pub fn partition(&self) -> std::ops::Range<u64> {
        let start = Self::BLOCKS_BEFORE * BLOCK;
        start as u64..(start + self.0.borrow().original.len()) as u64
    }

    /// Where `address` is in the partition, in bytes
    fn offset(&self, address: u32, blocks: usize) -> usize {
        let at = (address as usize * BLOCK)
            .checked_sub(Self::BLOCKS_BEFORE * BLOCK)
            .expect("before the partition");
        assert!(
            at + blocks * BLOCK <= self.0.borrow().original.len(),
            "after the partition"
        );
        at
    }
}

impl BlockDevice<BLOCK> for FaultyCard {
    type Error = ErrorKind;
    type Align = A4;

    async fn read(&mut self, address: u32, data: &mut [Aligned<A4, [u8; BLOCK]>]) -> Result<(), ErrorKind> {
        let at = self.offset(address, data.len());
        let mut buf = vec![0; data.len() * BLOCK];
        let result = self.0.borrow_mut().read(at, &mut buf);
        for (block, stored) in data.iter_mut().zip(buf.chunks_exact(BLOCK)) {
            block.copy_from_slice(stored);
        }
        result
    }

    async fn write(&mut self, address: u32, data: &[Aligned<A4, [u8; BLOCK]>]) -> Result<(), ErrorKind> {
        let at = self.offset(address, data.len());
        let buf: Vec<u8> = data.iter().flat_map(|block| block.iter().copied()).collect();
        self.0.borrow_mut().write(at, &buf)
    }

    async fn size(&mut self) -> Result<u64, ErrorKind> {
        self.0.borrow_mut().other()?;
        Ok(self.partition().end + BLOCK as u64)
    }
}

/// The medium as a stream of bytes, where each field the filesystem writes is a write of its own
pub struct FaultyStream {
    pub medium: Rc<RefCell<Medium>>,
    pub pos: u64,
}

impl ErrorType for FaultyStream {
    type Error = ErrorKind;
}

impl Read for FaultyStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
        let mut medium = self.medium.borrow_mut();
        let len = buf.len().min(medium.original.len() - self.pos as usize);
        medium.read(self.pos as usize, &mut buf[..len])?;
        self.pos += len as u64;
        Ok(len)
    }
}

impl Write for FaultyStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
        self.medium.borrow_mut().write(self.pos as usize, buf)?;
        self.pos += buf.len() as u64;
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), ErrorKind> {
        self.medium.borrow_mut().other()
    }
}

impl Seek for FaultyStream {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, ErrorKind> {
        let mut medium = self.medium.borrow_mut();
        medium.other()?;
        let len = medium.original.len() as i64;
        let new = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(n) => len + n,
            SeekFrom::Current(n) => self.pos as i64 + n,
        };
        assert!((0..=len).contains(&new), "seek off the disk");
        self.pos = new as u64;
        Ok(self.pos)
    }
}
