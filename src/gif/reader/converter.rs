use core::{iter, mem};

/// Represents one of the four GIF interlace passes.
///
/// GIF interlacing works in four passes:
/// - Pass 0: every 8th row, starting from row 0
/// - Pass 1: every 8th row, starting from row 4
/// - Pass 2: every 4th row, starting from row 2
/// - Pass 3: every 2nd row, starting from row 1
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pass(pub usize);

pub(crate) struct InterlaceIterator {
    len: u16,
    next: usize,
    pass: Pass,
}

impl InterlaceIterator {
    pub(crate) fn new(height: u16) -> Self {
        Self {
            len: height,
            next: 0,
            pass: Pass(0),
        }
    }
}

impl iter::Iterator for InterlaceIterator {
    type Item = (usize, Pass);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.len == 0 {
            return None;
        }
        let current_pass = self.pass;
        // although the pass never goes out of bounds thanks to len==0,
        // the optimizer doesn't see it. get()? avoids costlier panicking code.
        let mut next = self.next + *[8, 8, 4, 2].get(self.pass.0)?;
        while next >= self.len as usize {
            debug_assert!(self.pass.0 < 4);
            next = *[4, 2, 1, 0].get(self.pass.0)?;
            self.pass.0 += 1;
        }
        mem::swap(&mut next, &mut self.next);
        Some((next, current_pass))
    }
}

#[cfg(test)]
mod test {
    use alloc::vec::Vec;

    use super::{InterlaceIterator, Pass};

    #[rustfmt::skip]
    #[test]
    fn test_interlace_iterator_row() {
        for &(len, expect) in &[
            (0, &[][..]),
            (1, &[0][..]),
            (2, &[0, 1][..]),
            (3, &[0, 2, 1][..]),
            (4, &[0, 2, 1, 3][..]),
            (5, &[0, 4, 2, 1, 3][..]),
            (6, &[0, 4, 2, 1, 3, 5][..]),
            (7, &[0, 4, 2, 6, 1, 3, 5][..]),
            (8, &[0, 4, 2, 6, 1, 3, 5, 7][..]),
            (9, &[0, 8, 4, 2, 6, 1, 3, 5, 7][..]),
            (10, &[0, 8, 4, 2, 6, 1, 3, 5, 7, 9][..]),
            (11, &[0, 8, 4, 2, 6, 10, 1, 3, 5, 7, 9][..]),
            (12, &[0, 8, 4, 2, 6, 10, 1, 3, 5, 7, 9, 11][..]),
            (13, &[0, 8, 4, 12, 2, 6, 10, 1, 3, 5, 7, 9, 11][..]),
            (14, &[0, 8, 4, 12, 2, 6, 10, 1, 3, 5, 7, 9, 11, 13][..]),
            (15, &[0, 8, 4, 12, 2, 6, 10, 14, 1, 3, 5, 7, 9, 11, 13][..]),
            (16, &[0, 8, 4, 12, 2, 6, 10, 14, 1, 3, 5, 7, 9, 11, 13, 15][..]),
            (17, &[0, 8, 16, 4, 12, 2, 6, 10, 14, 1, 3, 5, 7, 9, 11, 13, 15][..]),
        ] {
            let iter = InterlaceIterator { len, next: 0, pass: Pass(0) };
            let lines = iter.map(|(r, _)| r).collect::<Vec<_>>();
            assert_eq!(lines, expect);
        }
    }

    #[rustfmt::skip]
    #[test]
    fn test_interlace_iterator_pass() {
        for &(len, expect) in &[
            (0, &[][..]),
            (1, &[0][..]),
            (2, &[0, 3][..]),
            (3, &[0, 2, 3][..]),
            (4, &[0, 2, 3, 3][..]),
            (5, &[0, 1, 2, 3, 3][..]),
            (6, &[0, 1, 2, 3, 3, 3][..]),
            (7, &[0, 1, 2, 2, 3, 3, 3][..]),
            (8, &[0, 1, 2, 2, 3, 3, 3, 3][..]),
            (9, &[0, 0, 1, 2, 2, 3, 3, 3, 3][..]),
            (10, &[0, 0, 1, 2, 2, 3, 3, 3, 3, 3][..]),
            (11, &[0, 0, 1, 2, 2, 2, 3, 3, 3, 3, 3][..]),
            (12, &[0, 0, 1, 2, 2, 2, 3, 3, 3, 3, 3, 3][..]),
            (13, &[0, 0, 1, 1, 2, 2, 2, 3, 3, 3, 3, 3, 3][..]),
            (14, &[0, 0, 1, 1, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3][..]),
            (15, &[0, 0, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3][..]),
            (16, &[0, 0, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3][..]),
            (17, &[0, 0, 0, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3][..]),
        ] {
            let iter = InterlaceIterator { len, next: 0, pass: Pass(0) };
            let passes = iter.map(|(_, p)| p.0).collect::<Vec<_>>();
            assert_eq!(passes, expect);
        }
    }

    #[test]
    fn interlace_max() {
        let iter = InterlaceIterator {
            len: 0xFFFF,
            next: 0,
            pass: Pass(0),
        };
        assert_eq!((65533, Pass(3)), iter.last().unwrap());
    }
}
