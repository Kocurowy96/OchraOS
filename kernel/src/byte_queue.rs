// SPDX-License-Identifier: GPL-2.0-only

//! Bytes that wait to be read, first in, first out: what is in a pipe or on its way to a socket.
//!
//! They are in frames of their own rather than on the kernel heap. With many full pipes they are
//! a lot of memory, which a program must not take from the kernel's reserve: [`frames::allocate`]
//! gives nothing any more once only that is left.

use alloc::collections::VecDeque;

use ochra_frame::mm::FRAME_SIZE;
use ochra_frame::mm::frames::{self, Frame};

const PAGE: usize = FRAME_SIZE as usize;

#[derive(Default)]
pub struct ByteQueue {
    pages: VecDeque<Frame>,
    /// Where the first byte is in the first page.
    start: usize,
    length: usize,
}

impl ByteQueue {
    pub fn len(&self) -> usize {
        self.length
    }

    /// How many pages it has.
    pub fn pages(&self) -> usize {
        self.pages.len()
    }

    /// How many it has with `count` more bytes.
    pub fn pages_with(&self, count: usize) -> usize {
        (self.start + self.length + count).div_ceil(PAGE)
    }

    /// Gets the memory for `count` more bytes, all of it or nothing.
    pub fn make_room(&mut self, count: usize) -> bool {
        let before = self.pages.len();
        let needed = self.pages_with(count);
        while self.pages.len() < needed {
            match frames::allocate() {
                Some(frame) => self.pages.push_back(frame),
                None => {
                    self.pages.truncate(before);
                    return false;
                }
            }
        }
        true
    }

    /// Adds as much of `data` as there is memory for, and returns how much.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let mut done = 0;
        while done < data.len() {
            let end = self.start + self.length;
            let (page, within) = (end / PAGE, end % PAGE);
            if page == self.pages.len() {
                match frames::allocate() {
                    Some(frame) => self.pages.push_back(frame),
                    None => break,
                }
            }
            let count = (PAGE - within).min(data.len() - done);
            self.pages[page].write_bytes(within, &data[done..done + count]);
            self.length += count;
            done += count;
        }
        done
    }

    /// Copies what comes after the first `skip` bytes, as much as `buffer` has room for (or as
    /// there is), and returns how much. Everything stays.
    pub fn peek(&self, skip: usize, buffer: &mut [u8]) -> usize {
        let total = buffer.len().min(self.length.saturating_sub(skip));
        let mut done = 0;
        while done < total {
            let at = self.start + skip + done;
            let (page, within) = (at / PAGE, at % PAGE);
            let count = (PAGE - within).min(total - done);
            self.pages[page].read_bytes(within, &mut buffer[done..done + count]);
            done += count;
        }
        total
    }

    /// Forgets the first `count` bytes (or all, if there are fewer).
    pub fn consume(&mut self, count: usize) {
        let count = count.min(self.length);
        self.length -= count;
        if self.length == 0 {
            // An empty queue needs no memory.
            self.pages.clear();
            self.start = 0;
            return;
        }
        self.start += count;
        self.pages.drain(..self.start / PAGE);
        self.start %= PAGE;
    }

    /// Takes as many bytes as `buffer` has room for (or as there are), and returns how many.
    pub fn pop(&mut self, buffer: &mut [u8]) -> usize {
        let count = self.peek(0, buffer);
        self.consume(count);
        count
    }
}
