//! An SD card on a SPI bus, with a fault at a chosen point.
//!
//! [`Card`] follows section 7 of the SD physical layer specification: it takes one byte and gives one
//! byte at a time, checks the CRC of commands and data, and only takes the commands that its state allows. It is
//! written apart from the driver, and shares nothing with it.

// Each test file uses a part of this
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::spi::{ErrorKind, ErrorType, Operation, SpiDevice};

pub const BLOCK: usize = 512;
pub const BLOCKS: u32 = 1024;

/// Bytes the card takes for things, so that the driver has to wait
const BUSY: usize = 5;
const READ_DELAY: usize = 3;

const IN_IDLE_STATE: u8 = 0x01;
const ILLEGAL_COMMAND: u8 = 0x04;
const COM_CRC_ERROR: u8 = 0x08;
const ADDRESS_ERROR: u8 = 0x20;
const PARAMETER_ERROR: u8 = 0x40;

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// Waits for a command
    Transfer,
    /// Sends one block after another, the next one being this
    Read(u32),
    /// Waits for the token before a block of data
    WaitForData { block: u32, multiple: bool },
    ReceiveData {
        block: u32,
        multiple: bool,
        data: Vec<u8>,
    },
    /// A block was refused, and so is everything up to the end of the command
    RefuseData { left: usize },
}

/// A way for the card to refuse something it was asked, though it got the question
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Command number `n` gets this response and is not executed
    Command { n: usize, response: u8 },
    /// The block number `n` to write gets this data response and is not stored
    Data { n: usize, response: u8 },
    /// The block number `n` to write is accepted, but storing it fails, which only the status tells
    Store { n: usize },
    /// The block number `n` to read gives an error token
    Read { n: usize },
}

pub struct Card {
    pub blocks: BTreeMap<u32, [u8; BLOCK]>,
    /// How many of each the card has had
    pub commands: usize,
    pub blocks_received: usize,
    pub blocks_sent: usize,
    pub refusal: Option<Refusal>,

    high_capacity: bool,
    state: State,
    ready: bool,
    check_crc: bool,
    application_command: bool,
    /// How often the card still says that it is not ready yet
    starts: usize,
    frame: Vec<u8>,
    output: VecDeque<u8>,
    busy: usize,
    /// The second byte of the status, which is cleared when it is read
    status: u8,
}

impl Card {
    /// A card that just got power
    pub fn new(blocks: BTreeMap<u32, [u8; BLOCK]>) -> Self {
        Self {
            blocks,
            commands: 0,
            blocks_received: 0,
            blocks_sent: 0,
            refusal: None,
            high_capacity: true,
            state: State::Transfer,
            ready: false,
            check_crc: false,
            application_command: false,
            starts: 2,
            frame: Vec::new(),
            output: VecDeque::new(),
            busy: 0,
            status: 0,
        }
    }

    /// A card that takes addresses in bytes
    pub fn standard_capacity(blocks: BTreeMap<u32, [u8; BLOCK]>) -> Self {
        Self {
            high_capacity: false,
            ..Self::new(blocks)
        }
    }

    fn exchange(&mut self, input: u8) -> u8 {
        if self.output.is_empty() && self.busy == 0 {
            if let State::Read(block) = self.state {
                self.send_block(block);
                self.state = State::Read(block + 1);
            }
        }
        let (output, busy) = match self.output.pop_front() {
            Some(byte) => (byte, false),
            None if self.busy > 0 => {
                self.busy -= 1;
                (0x00, true)
            }
            None => (0xFF, false),
        };
        if !busy {
            self.receive(input);
        }
        output
    }

    fn receive(&mut self, input: u8) {
        match &mut self.state {
            State::ReceiveData { data, .. } => {
                data.push(input);
                if data.len() == BLOCK + 2 {
                    self.receive_block();
                }
                return;
            }
            State::RefuseData { left: left @ 1.. } => {
                *left -= 1;
                if *left == 0 {
                    self.output.push_back(0x0D);
                }
                return;
            }
            State::WaitForData { block, multiple } if self.frame.is_empty() => {
                if input == if *multiple { 0xFC } else { 0xFE } {
                    self.state = State::ReceiveData {
                        block: *block,
                        multiple: *multiple,
                        data: Vec::new(),
                    };
                    return;
                }
                if input == 0xFD && *multiple {
                    self.end_write();
                    return;
                }
            }
            State::RefuseData { left: left @ 0 } if self.frame.is_empty() => {
                if input == 0xFC {
                    *left = BLOCK + 2;
                    return;
                }
                if input == 0xFD {
                    self.end_write();
                    return;
                }
            }
            _ => {}
        }
        if !self.frame.is_empty() || input & 0xC0 == 0x40 {
            self.frame.push(input);
            if self.frame.len() == 6 {
                let frame = std::mem::take(&mut self.frame);
                self.command(frame.try_into().unwrap());
            }
        }
    }

    fn end_write(&mut self) {
        self.state = State::Transfer;
        // One byte passes before the card shows that it is busy
        self.output.push_back(0xFF);
        self.busy = BUSY;
    }

    fn command(&mut self, frame: [u8; 6]) {
        let number = frame[0] & 0x3F;
        let argument = u32::from_be_bytes(frame[1..5].try_into().unwrap());
        let idle = if self.ready { 0 } else { IN_IDLE_STATE };
        let is_application_command = std::mem::take(&mut self.application_command);

        // While data goes either way, only these end it or reset the card. A card that sends data has no line free for
        // another response.
        let allowed = match self.state {
            State::Transfer => self.output.is_empty(),
            _ => matches!(number, 0 | 12),
        };
        if !allowed {
            if matches!(
                self.state,
                State::WaitForData { .. } | State::RefuseData { .. }
            ) {
                self.respond(&[ILLEGAL_COMMAND | idle]);
            }
            return;
        }
        if (self.check_crc || matches!(number, 0 | 8)) && crc7(&frame[..5]) != frame[5] {
            self.respond(&[COM_CRC_ERROR | idle]);
            return;
        }

        let n = self.commands;
        self.commands += 1;
        if let Some(Refusal::Command {
            n: refused,
            response,
        }) = self.refusal
        {
            if n == refused {
                self.respond(&[response | idle]);
                return;
            }
        }
        match (number, is_application_command) {
            (0, _) => {
                *self = Self {
                    commands: self.commands,
                    blocks_received: self.blocks_received,
                    blocks_sent: self.blocks_sent,
                    refusal: self.refusal,
                    high_capacity: self.high_capacity,
                    ..Self::new(std::mem::take(&mut self.blocks))
                };
                self.respond(&[IN_IDLE_STATE]);
            }
            (8, false) => self.respond(&[idle, 0, 0, (argument >> 8) as u8 & 0xF, argument as u8]),
            (59, false) => {
                self.check_crc = argument & 1 != 0;
                self.respond(&[idle]);
            }
            (55, false) => {
                self.application_command = true;
                self.respond(&[idle]);
            }
            (41, true) => {
                self.ready = self.starts == 0;
                self.starts = self.starts.saturating_sub(1);
                self.respond(&[if self.ready { 0 } else { IN_IDLE_STATE }]);
            }
            (58, false) => {
                let power_up = u8::from(self.ready) << 7;
                let high_capacity = u8::from(self.ready && self.high_capacity) << 6;
                self.respond(&[idle, power_up | high_capacity, 0xFF, 0x80, 0x00]);
            }
            (12, false) if self.state == State::Transfer => self.respond(&[ILLEGAL_COMMAND | idle]),
            (12, false) => {
                let was_reading = matches!(self.state, State::Read(_));
                self.state = State::Transfer;
                self.output.clear();
                if was_reading {
                    // The byte after the command is a rest of the data and means nothing
                    self.output.push_back(0x3F);
                }
                self.respond(&[0]);
                self.busy = BUSY;
            }
            _ if !self.ready => self.respond(&[ILLEGAL_COMMAND | idle]),
            (9, false) => {
                let csd = if self.high_capacity {
                    // Version 2, 512 bytes a block, and the size in units of 1024 blocks less 1
                    1_u128 << 126 | 9 << 80 | u128::from(BLOCKS / 1024 - 1) << 48
                } else {
                    // Version 1, 1024 bytes a block as a 2 GB card has, and the size in units of 4 blocks less 1
                    10_u128 << 80 | u128::from(BLOCKS / 2 / 4 - 1) << 62
                };
                let mut csd = csd.to_be_bytes();
                csd[15] = crc7(&csd[..15]);
                self.respond(&[0]);
                self.send_data(&csd);
            }
            (10, false) => {
                let mut cid = *b"\x03SDFAKE1\x10\x12\x34\x56\x78\x01\xA1\0";
                cid[15] = crc7(&cid[..15]);
                self.respond(&[0]);
                self.send_data(&cid);
            }
            (13, false) => {
                let status = std::mem::take(&mut self.status);
                self.respond(&[0, status]);
            }
            (23, true) => self.respond(&[0]),
            (16, false) if argument == BLOCK as u32 => self.respond(&[0]),
            (17 | 18 | 24 | 25, false) => {
                let unit = if self.high_capacity { 1 } else { BLOCK as u32 };
                let block = argument / unit;
                if argument % unit != 0 {
                    self.respond(&[ADDRESS_ERROR]);
                    return;
                }
                if block >= BLOCKS {
                    self.respond(&[PARAMETER_ERROR]);
                    return;
                }
                self.respond(&[0]);
                match number {
                    17 => self.send_block(block),
                    18 => self.state = State::Read(block),
                    _ => {
                        let multiple = number == 25;
                        self.state = State::WaitForData { block, multiple };
                    }
                }
            }
            _ => self.respond(&[ILLEGAL_COMMAND]),
        }
    }

    /// Sends a response, a byte after the command.
    fn respond(&mut self, response: &[u8]) {
        self.output.push_back(0xFF);
        self.output.extend(response);
    }

    fn send_block(&mut self, block: u32) {
        let n = self.blocks_sent;
        self.blocks_sent += 1;
        if block >= BLOCKS || self.refusal == Some(Refusal::Read { n }) {
            self.output.extend([0xFF; READ_DELAY]);
            self.output.push_back(0x08);
            if let State::Read(_) = self.state {
                // Nothing more comes, but only the end of the command ends it
                self.output.extend([0xFF; 2000]);
            }
            return;
        }
        let data = self.block(block);
        self.send_data(&data);
    }

    fn send_data(&mut self, data: &[u8]) {
        self.output.extend([0xFF; READ_DELAY]);
        self.output.push_back(0xFE);
        self.output.extend(data);
        self.output.extend(crc16(data).to_be_bytes());
    }

    fn receive_block(&mut self) {
        let state = std::mem::replace(&mut self.state, State::Transfer);
        let State::ReceiveData {
            block,
            multiple,
            data,
        } = state
        else {
            unreachable!()
        };
        let n = self.blocks_received;
        self.blocks_received += 1;
        let (data, crc) = data.split_at(BLOCK);

        let response = match self.refusal {
            Some(Refusal::Data {
                n: refused,
                response,
            }) if n == refused => response,
            _ if self.check_crc && crc16(data).to_be_bytes() != crc => 0x0B,
            _ if block >= BLOCKS => 0x0D,
            _ => 0x05,
        };
        // The top three bits can be anything
        self.output.push_back(0xE0 | response);
        let accepted = response == 0x05;
        if accepted {
            if self.refusal == Some(Refusal::Store { n }) {
                self.status |= 0x04;
            } else {
                self.blocks.insert(block, data.try_into().unwrap());
            }
            self.busy = BUSY;
        }
        if multiple {
            self.state = if accepted {
                State::WaitForData {
                    block: block + 1,
                    multiple,
                }
            } else {
                State::RefuseData { left: 0 }
            };
        }
    }

    pub fn block(&self, block: u32) -> [u8; BLOCK] {
        self.blocks.get(&block).copied().unwrap_or([0; BLOCK])
    }
}

fn crc7(data: &[u8]) -> u8 {
    let mut remainder = 0_u16;
    for bit in data
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |i| byte >> i & 1))
        .chain([0; 7])
    {
        remainder = remainder << 1 | u16::from(bit);
        if remainder & 0x80 != 0 {
            remainder ^= 0x89;
        }
    }
    (remainder as u8) << 1 | 1
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0_u16;
    for byte in data {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                crc << 1 ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// SPI transfer number `n` gives an error, after this many eighths of its bytes
    Transfer { n: usize, eighths: usize },
    /// One bit of byte number `n` from the driver to the card changes
    ToCard { n: usize, bit: u8 },
    /// One bit of byte number `n` from the card to the driver changes
    FromCard { n: usize, bit: u8 },
    /// The card has no power from byte number `n` on, until [`Bus::reconnect`]
    Gone { n: usize },
}

pub struct Bus {
    pub card: Card,
    pub transfers: usize,
    pub bytes: usize,
    pub fault: Option<Fault>,
    milliseconds: Rc<Cell<u64>>,
}

impl Bus {
    pub fn new(card: Card) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            card,
            transfers: 0,
            bytes: 0,
            fault: None,
            milliseconds: Rc::default(),
        }))
    }

    /// Starts to count from 0 again, for a fault in what comes next.
    pub fn start(&mut self, fault: Option<Fault>, refusal: Option<Refusal>) {
        (self.transfers, self.bytes, self.fault) = (0, 0, fault);
        (
            self.card.commands,
            self.card.blocks_received,
            self.card.blocks_sent,
        ) = (0, 0, 0);
        self.card.refusal = refusal;
    }

    /// Ends the fault. A card that was gone gets power again, so it knows nothing but the stored blocks.
    pub fn reconnect(&mut self) {
        if let Some(Fault::Gone { .. }) = self.fault {
            self.card = Card::new(std::mem::take(&mut self.card.blocks));
        }
        self.start(None, None);
    }

    fn exchange(&mut self, mut byte: u8) -> u8 {
        let n = self.bytes;
        self.bytes += 1;
        match self.fault {
            Some(Fault::Gone { n: from }) if n >= from => return 0xFF,
            Some(Fault::ToCard { n: at, bit }) if n == at => byte ^= 1 << bit,
            _ => {}
        }
        let answer = self.card.exchange(byte);
        match self.fault {
            Some(Fault::FromCard { n: at, bit }) if n == at => answer ^ 1 << bit,
            _ => answer,
        }
    }
}

/// The driver's end of the bus
pub struct Spi(pub Rc<RefCell<Bus>>);

impl ErrorType for Spi {
    type Error = ErrorKind;
}

impl SpiDevice for Spi {
    async fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), ErrorKind> {
        // Lets a timeout that runs next to this have its turn
        let mut waited = false;
        poll_fn(|_| {
            if std::mem::replace(&mut waited, true) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;

        let mut bus = self.0.borrow_mut();
        bus.milliseconds.set(bus.milliseconds.get() + 1);
        let n = bus.transfers;
        bus.transfers += 1;
        let len: usize = operations
            .iter()
            .map(|operation| match operation {
                Operation::Read(words) => words.len(),
                Operation::Write(words) => words.len(),
                Operation::TransferInPlace(words) => words.len(),
                Operation::Transfer(read, write) => read.len().max(write.len()),
                Operation::DelayNs(_) => 0,
            })
            .sum();
        let mut left = match bus.fault {
            Some(Fault::Transfer { n: at, eighths }) if n == at => Some(len * eighths / 8),
            _ => None,
        };
        let fails = left.is_some();
        let mut exchange = |byte| match &mut left {
            Some(0) => 0xFF,
            Some(left) => {
                *left -= 1;
                bus.exchange(byte)
            }
            None => bus.exchange(byte),
        };
        for operation in operations {
            match operation {
                Operation::Read(words) => words.iter_mut().for_each(|word| *word = exchange(0xFF)),
                Operation::Write(words) => words.iter().for_each(|word| {
                    exchange(*word);
                }),
                Operation::TransferInPlace(words) => {
                    words.iter_mut().for_each(|word| *word = exchange(*word))
                }
                Operation::Transfer(..) | Operation::DelayNs(_) => unimplemented!(),
            }
        }
        if fails {
            Err(ErrorKind::Other)
        } else {
            Ok(())
        }
    }
}

/// Time passes by a millisecond for each SPI transfer.
#[derive(Clone)]
pub struct Delay(Rc<Cell<u64>>);

impl Delay {
    pub fn new(bus: &Rc<RefCell<Bus>>) -> Self {
        Self(Rc::clone(&bus.borrow().milliseconds))
    }
}

impl DelayNs for Delay {
    async fn delay_ns(&mut self, ns: u32) {
        let end = self.0.get() + u64::from(ns).div_ceil(1_000_000);
        poll_fn(|_| {
            if self.0.get() >= end {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    async fn delay_ms(&mut self, ms: u32) {
        let end = self.0.get() + u64::from(ms);
        poll_fn(|_| {
            if self.0.get() >= end {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Runs a future that never waits for anything but its turn.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

#[test]
fn checksums_match_the_examples_in_the_specification() {
    assert_eq!(crc7(&[0x40, 0, 0, 0, 0]), 0x95);
    assert_eq!(crc7(&[0x51, 0, 0, 0, 0]), 0x55);
    assert_eq!(crc16(&[0xFF; 512]), 0x7FA1);
}
