//! Reuse per-worker DirectStorage read and intermediate buffers.
//!
//! The title can submit hundreds of thousands of small reads per session.
//! Retaining a small initialized high-water buffer per worker avoids a Vec
//! allocation and deallocation for every file read and two-stage decode.
//! The retention ceiling is deliberately conservative for 16 GiB systems.

use std::cell::RefCell;
use std::collections::TryReserveError;
use std::ops::{Deref, DerefMut};

/// Maximum combined capacity retained by one worker for both scratch slots.
pub(super) const RETAIN_CAP: usize = 8 << 20;

#[derive(Clone, Copy)]
enum Slot {
    Read,
    Intermediate,
}

thread_local! {
    static IDLE: RefCell<[Vec<u8>; 2]> = const { RefCell::new([Vec::new(), Vec::new()]) };
}

/// Request-owned bytes. The allocation returns to this worker only after the
/// request has finished using it. `len` limits the visible prefix; the Vec
/// retains its initialized high-water mark to make future reuse safe.
pub(super) struct Scratch {
    bytes: Vec<u8>,
    len: usize,
    slot: Slot,
}

impl Scratch {
    pub(super) fn read(len: usize) -> Result<Self, TryReserveError> {
        Self::take(Slot::Read, len)
    }

    pub(super) fn intermediate(len: usize) -> Result<Self, TryReserveError> {
        Self::take(Slot::Intermediate, len)
    }

    fn take(slot: Slot, len: usize) -> Result<Self, TryReserveError> {
        let mut bytes = if (1..=RETAIN_CAP).contains(&len) {
            IDLE.with_borrow_mut(|idle| {
                let index = slot as usize;
                if len.saturating_add(idle[1 - index].capacity()) <= RETAIN_CAP {
                    std::mem::take(&mut idle[index])
                } else if matches!(slot, Slot::Read) && idle[Slot::Intermediate as usize].len() >= len {
                    // A previous two-stage decode may occupy the allowance.
                    // Ordinary reads may reuse it once that request has ended.
                    std::mem::take(&mut idle[Slot::Intermediate as usize])
                } else {
                    Vec::new()
                }
            })
        } else {
            Vec::new()
        };

        if bytes.len() < len {
            let target_cap = if len <= RETAIN_CAP {
                len.next_power_of_two().min(RETAIN_CAP)
            } else {
                len
            };
            if bytes.capacity() < target_cap {
                bytes.try_reserve_exact(target_cap - bytes.len())?;
            }
            bytes.resize(len, 0);
        }
        Ok(Self { bytes, len, slot })
    }

    pub(super) fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }
}

impl Deref for Scratch {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[..self.len]
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let cap = self.bytes.capacity();
        if !(1..=RETAIN_CAP).contains(&cap) {
            return;
        }
        let _ = IDLE.try_with(|cell| {
            let Ok(mut idle) = cell.try_borrow_mut() else {
                return;
            };
            let slot = self.slot as usize;
            if cap > idle[slot].capacity() && cap + idle[1 - slot].capacity() <= RETAIN_CAP {
                idle[slot] = std::mem::take(&mut self.bytes);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_and_intermediate_buffers_reuse_initialized_storage() {
        let mut source = Scratch::read(8192).unwrap();
        source.fill(0x2a);
        let mut packed = Scratch::intermediate(16384).unwrap();
        packed.fill(0x7a);
        packed.truncate(12);
        assert_eq!(&*packed, &[0x7a; 12]);
        assert_eq!(&*source, &[0x2a; 8192]);
        let addresses = (source.as_ptr(), packed.as_ptr());
        drop((source, packed));

        let source = Scratch::read(4).unwrap();
        let packed = Scratch::intermediate(512).unwrap();
        assert_eq!((source.as_ptr(), packed.as_ptr()), addresses);
        assert_eq!(&*source, &[0x2a; 4]);
        assert_eq!(&*packed, &[0x7a; 512]);
    }

    #[test]
    fn retained_capacity_never_exceeds_per_worker_limit() {
        let source = Scratch::read(RETAIN_CAP / 2).unwrap();
        let at = source.as_ptr();
        drop(source);
        drop(Scratch::intermediate(RETAIN_CAP / 2).unwrap());
        drop(Scratch::read(RETAIN_CAP / 2 + 1).unwrap());
        drop(Scratch::intermediate(RETAIN_CAP / 2 + 1).unwrap());
        drop(Scratch::read(RETAIN_CAP + 1).unwrap());
        IDLE.with_borrow(|idle| {
            assert!(idle.iter().map(Vec::capacity).sum::<usize>() <= RETAIN_CAP);
        });
        assert_eq!(Scratch::read(1).unwrap().as_ptr(), at);
    }

    #[test]
    fn zero_length_buffers_are_valid_and_do_not_enter_the_idle_pool() {
        let empty = Scratch::read(0).unwrap();
        assert!(empty.is_empty());
        drop(empty);
        IDLE.with_borrow(|idle| {
            assert!(idle.iter().all(Vec::is_empty));
        });
    }
}
