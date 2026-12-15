//! Reads and writes on an SD card, with a fault at every point at which there can be one.
//!
//! Each operation first runs without a fault, to count what it does on the bus. It then runs again for each SPI transfer
//! that can fail, each byte that can be damaged on its way or after which the card can be pulled out, and each thing
//! the card can refuse. However it ends:
//!
//! * If the driver says that a read or a write worked, it did.
//! * No block that was not to be written has changed, and no block holds half of the data.
//! * The driver still works once the fault is over, if need be after `init`.

mod fake_card;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::rc::Rc;

use aligned::{Aligned, A4};
use sdspi::{Error, SdSpi};

use fake_card::{block_on, Bus, Card, Delay, Fault, Refusal, Spi, BLOCK, BLOCKS};

type Driver = SdSpi<Spi, Delay, A4>;
type Block = Aligned<A4, [u8; BLOCK]>;

const FIRST: u32 = 100;

/// What is in the blocks before and after a write. These bytes mean something to the card or the driver in another
/// place: tokens, responses, the start of a command, and the line at rest.
fn content(seed: u32) -> [u8; BLOCK] {
    const BYTES: [u8; 16] = [
        0xFF, 0x00, 0x05, 0xFE, 0xFC, 0xFD, 0x40, 0x4C, 0x01, 0xE5, 0x58, 0x00, 0xFF, 0x0B, 0x51,
        0x00,
    ];
    let mut random = u64::from(seed).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    std::array::from_fn(|_| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        BYTES[(random >> 32) as usize % 16]
    })
}

fn stored() -> BTreeMap<u32, [u8; BLOCK]> {
    (FIRST - 8..FIRST + 8)
        .map(|block| (block, content(block)))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Read(usize),
    Write(usize),
}

impl Op {
    fn new_content(i: usize) -> [u8; BLOCK] {
        content(1000 + i as u32)
    }

    async fn run(self, driver: &mut Driver, what: &str) -> Result<(), Error> {
        match self {
            Self::Read(n) => {
                let mut data: Vec<Block> = vec![Aligned([0xAA; BLOCK]); n];
                driver.read(FIRST, &mut data).await?;
                for (block, data) in (FIRST..).zip(&data) {
                    assert!(
                        **data == content(block),
                        "{what}: read something else from block {block}"
                    );
                }
            }
            Self::Write(n) => {
                let data: Vec<Block> = (0..n).map(|i| Aligned(Self::new_content(i))).collect();
                driver.write(FIRST, &data).await?;
            }
        }
        Ok(())
    }

    /// Asserts that the card only holds what it can after this operation, and if it is `done`, all of it.
    fn check(self, card: &Card, done: bool, what: &str) {
        let written = match self {
            Self::Read(_) => 0,
            Self::Write(n) => n,
        };
        let stored = stored();
        for (block, content) in &card.blocks {
            let new = block
                .checked_sub(FIRST)
                .map(|i| i as usize)
                .filter(|&i| i < written);
            let was = stored.get(block) == Some(content);
            let is_new = new.is_some_and(|i| *content == Self::new_content(i));
            assert!(was || is_new, "{what}: block {block} holds something else");
            assert!(
                !done || new.is_none() || is_new,
                "{what}: block {block} was not written"
            );
        }
    }
}

async fn init() -> (Driver, Rc<RefCell<Bus>>) {
    let bus = Bus::new(Card::new(stored()));
    let mut driver = Driver::new(Spi(Rc::clone(&bus)), Delay::new(&bus));
    driver.init().await.unwrap();
    (driver, bus)
}

/// Runs `op` with this fault, and some more after it.
async fn fail(op: Op, fault: Option<Fault>, refusal: Option<Refusal>) {
    let what = match (fault, refusal) {
        (Some(fault), _) => format!("{op:?}, {fault:?}"),
        (_, refusal) => format!("{op:?}, {refusal:?}"),
    };
    let (mut driver, bus) = init().await;
    bus.borrow_mut().start(fault, refusal);
    let result = op.run(&mut driver, &what).await;
    op.check(&bus.borrow().card, result.is_ok(), &what);

    bus.borrow_mut().reconnect();
    if let Some(Fault::Gone { .. }) = fault {
        // A card that has just got power does not take these yet, and the driver must notice
        let again = op.run(&mut driver, &what).await;
        op.check(&bus.borrow().card, again.is_ok(), &what);
        driver
            .init()
            .await
            .unwrap_or_else(|err| panic!("{what}: init after it: {err:?}"));
    }
    let what = format!("{what}, which gave {result:?}, then again");
    repeat(op, &mut driver, &bus, &what).await;
}

/// Runs `op` until it works, which it must soon.
async fn repeat(op: Op, driver: &mut Driver, bus: &RefCell<Bus>, what: &str) {
    let mut errors = Vec::new();
    while errors.len() < 2 {
        let result = op.run(driver, what).await;
        op.check(&bus.borrow().card, result.is_ok(), what);
        match result {
            Ok(()) => return,
            Err(err) => errors.push(err),
        }
    }
    panic!("{what}: does not work any more: {errors:?}");
}

/// How many transfers, bytes, commands, and blocks of data `op` takes
async fn count(op: Op) -> (usize, usize, usize, usize) {
    let (mut driver, bus) = init().await;
    bus.borrow_mut().start(None, None);
    op.run(&mut driver, "no fault").await.unwrap();
    let bus = bus.borrow();
    op.check(&bus.card, true, "no fault");
    let blocks = bus.card.blocks_received.max(bus.card.blocks_sent);
    (bus.transfers, bus.bytes, bus.card.commands, blocks)
}

const OPS: [Op; 4] = [Op::Read(1), Op::Read(3), Op::Write(1), Op::Write(3)];

#[test]
fn without_a_fault() {
    block_on(async {
        for first in OPS {
            for second in OPS {
                let (mut driver, bus) = init().await;
                first.run(&mut driver, "first").await.unwrap();
                first.check(&bus.borrow().card, true, "first");
                // `second` reads what was stored at first
                let data: Vec<Block> = (FIRST..FIRST + 3).map(|b| Aligned(content(b))).collect();
                let result = driver.write(FIRST, &data).await;
                assert_eq!(result, Ok(()), "write after {first:?}");
                let result = second.run(&mut driver, "second").await;
                assert_eq!(result, Ok(()), "{second:?} after {first:?} and a write");
                second.check(&bus.borrow().card, true, "second");
            }
        }
    });
}

#[test]
fn a_transfer_fails() {
    block_on(async {
        for op in OPS {
            for n in 0..count(op).await.0 {
                for eighths in [0, 1, 4, 7, 8] {
                    fail(op, Some(Fault::Transfer { n, eighths }), None).await;
                }
            }
        }
    });
}

#[test]
fn a_bit_changes_on_its_way_to_the_card() {
    block_on(async {
        for op in OPS {
            for n in 0..count(op).await.1 {
                for bit in 0..8 {
                    fail(op, Some(Fault::ToCard { n, bit }), None).await;
                }
            }
        }
    });
}

#[test]
fn a_bit_changes_on_its_way_from_the_card() {
    block_on(async {
        for op in OPS {
            for n in 0..count(op).await.1 {
                for bit in 0..8 {
                    fail(op, Some(Fault::FromCard { n, bit }), None).await;
                }
            }
        }
    });
}

/// As when the read or write is in a `select` with something else that ends first.
#[test]
fn the_future_is_dropped() {
    for op in OPS {
        for polls in 0..block_on(count(op)).0 {
            let what = format!("{op:?}, dropped after {polls} polls");
            let (mut driver, bus) = block_on(init());
            {
                let mut future = std::pin::pin!(op.run(&mut driver, &what));
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                for _ in 0..polls {
                    assert!(future.as_mut().poll(&mut context).is_pending(), "{what}");
                }
            }
            op.check(&bus.borrow().card, false, &what);
            block_on(repeat(op, &mut driver, &bus, &what));
        }
    }
}

#[test]
fn the_card_is_pulled_out() {
    block_on(async {
        for op in OPS {
            for n in 0..count(op).await.1 {
                fail(op, Some(Fault::Gone { n }), None).await;
            }
        }
    });
}

#[test]
fn the_card_refuses() {
    block_on(async {
        for op in OPS {
            let (_, _, commands, blocks) = count(op).await;
            let mut refusals = Vec::new();
            for n in 0..commands {
                // Illegal command, CRC error, address error, parameter error
                refusals.extend(
                    [0x04, 0x08, 0x20, 0x40].map(|response| Refusal::Command { n, response }),
                );
            }
            for n in 0..blocks {
                match op {
                    Op::Read(_) => refusals.push(Refusal::Read { n }),
                    Op::Write(_) => refusals.extend([
                        // CRC error and write error
                        Refusal::Data { n, response: 0x0B },
                        Refusal::Data { n, response: 0x0D },
                        Refusal::Store { n },
                    ]),
                }
            }
            for refusal in refusals {
                fail(op, None, Some(refusal)).await;
            }
        }
    });
}

#[test]
fn blocks_after_the_end_of_the_card() {
    block_on(async {
        for n in [1, 3] {
            for start in [BLOCKS - 1, BLOCKS, BLOCKS + 5] {
                let in_range = start + n as u32 <= BLOCKS;
                let (mut driver, bus) = init().await;
                let mut data: Vec<Block> = vec![Aligned([0x77; BLOCK]); n];
                let written = driver.write(start, &data).await;
                assert_eq!(
                    written.is_ok(),
                    in_range,
                    "write {n} blocks at {start}: {written:?}"
                );
                let read = driver.read(start, &mut data).await;
                assert_eq!(
                    read.is_ok(),
                    in_range,
                    "read {n} blocks at {start}: {read:?}"
                );

                assert!(bus.borrow().card.blocks.keys().all(|&block| block < BLOCKS));
                for op in OPS {
                    op.run(&mut driver, "after it").await.unwrap();
                    driver
                        .write(
                            FIRST,
                            &(FIRST..FIRST + 3)
                                .map(|b| Aligned(content(b)))
                                .collect::<Vec<Block>>(),
                        )
                        .await
                        .unwrap();
                }
            }
        }
    });
}

#[test]
fn init_fails() {
    block_on(async {
        let (_, bus) = init().await;
        let (transfers, bytes) = (bus.borrow().transfers, bus.borrow().bytes);
        let faults = (0..transfers)
            .flat_map(|n| [0, 4, 8].map(|eighths| Fault::Transfer { n, eighths }))
            .chain((0..bytes).flat_map(|n| [0, 7].map(|bit| Fault::ToCard { n, bit })))
            .chain((0..bytes).flat_map(|n| [0, 7].map(|bit| Fault::FromCard { n, bit })))
            .chain((0..bytes).map(|n| Fault::Gone { n }));
        for fault in faults {
            let what = format!("init, {fault:?}");
            let bus = Bus::new(Card::new(stored()));
            let mut driver = Driver::new(Spi(Rc::clone(&bus)), Delay::new(&bus));
            bus.borrow_mut().start(Some(fault), None);
            let result = driver.init().await;
            bus.borrow_mut().reconnect();
            if result.is_err() {
                driver
                    .init()
                    .await
                    .unwrap_or_else(|err| panic!("{what}: init again: {err:?}"));
            }
            assert_eq!(
                driver.size().await.unwrap(),
                u64::from(BLOCKS) * 512,
                "{what}: size"
            );
            for op in OPS {
                repeat(op, &mut driver, &bus, &format!("{what}, {op:?}")).await;
                let data: Vec<Block> = (FIRST..FIRST + 3).map(|b| Aligned(content(b))).collect();
                driver.write(FIRST, &data).await.unwrap();
            }
        }
    });
}

/// Cards of up to 2 GB are addressed in bytes and not in blocks.
#[test]
fn standard_capacity() {
    block_on(async {
        let bus = Bus::new(Card::standard_capacity(stored()));
        let mut driver = Driver::new(Spi(Rc::clone(&bus)), Delay::new(&bus));
        driver.init().await.unwrap();
        assert_eq!(driver.size().await.unwrap(), u64::from(BLOCKS) * 512);

        let mut expected = stored();
        for (start, n) in [
            (0, 1),
            (512, 1),
            (513, 3),
            (FIRST, 1),
            (FIRST, 3),
            (BLOCKS - 3, 3),
        ] {
            let data: Vec<Block> = (start..start + n)
                .map(|b| Aligned(content(5000 + b)))
                .collect();
            driver.write(start, &data).await.unwrap();
            expected.extend((start..start + n).map(|b| (b, content(5000 + b))));
            assert!(
                bus.borrow().card.blocks == expected,
                "{n} blocks at {start}"
            );

            let mut read: Vec<Block> = vec![Aligned([0; BLOCK]); n as usize];
            driver.read(start, &mut read).await.unwrap();
            assert!(
                read.iter().zip(&data).all(|(a, b)| **a == **b),
                "{n} blocks at {start}"
            );
        }
        // In bytes, this one is at 2^32 + 0
        let data: [Block; 1] = [Aligned([0x77; BLOCK])];
        for start in [BLOCKS, 1 << 23] {
            driver.write(start, &data).await.unwrap_err();
            assert!(bus.borrow().card.blocks == expected, "block {start}");
        }
    });
}
