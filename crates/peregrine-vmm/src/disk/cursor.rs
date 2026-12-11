//! 在一组 [`IoBuf`] 上按字节数往前走的游标。
//!
//! 套了几层的后端（组合盘里的 COW 盘里的 sparse 镜像）经常要把一个请求拆成几段，分别交给
//! 不同的下层，而拆分点不一定落在缓冲区的边界上。游标负责算出每一段对应哪些缓冲区：
//! 恰好由完整的缓冲区组成时直接借用调用方的数组，否则在栈上拼一小批。两种情况都不碰堆，
//! 最常见的「整个请求落在同一个下层里」更是把调用方的数组原样传下去。

use std::io;
use std::ptr;

use super::IoBuf;

/// 栈上一批最多拼多少段。Linux 一个块请求通常只有几段到几十段，超过的分几批交出去。
const BATCH: usize = 32;

pub(crate) struct Cursor<'a> {
    bufs: &'a [IoBuf],
    /// 当前走到第几个缓冲区，以及它已经用掉多少字节。
    idx: usize,
    used: usize,
}

fn short() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "缓冲区比请求的长度短")
}

impl<'a> Cursor<'a> {
    pub fn new(bufs: &'a [IoBuf]) -> Cursor<'a> {
        Cursor { bufs, idx: 0, used: 0 }
    }

    /// 把接下来 `len` 字节对应的缓冲区交给 `f`。`f` 可能被调用多次，第一个参数是这一批
    /// 缓冲区相对本次 `take` 起点的字节偏移。
    ///
    /// # Safety
    /// 构造游标时给的每段缓冲区都必须指向有效内存（`f` 拿到的指针由它们偏移而来）。
    pub unsafe fn take(
        &mut self,
        len: usize,
        mut f: impl FnMut(u64, &[IoBuf]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut done = 0usize;
        while done < len {
            let want = len - done;
            if self.used == 0 {
                // 从缓冲区边界起步：看看是不是正好有一串完整的缓冲区凑成 want 字节。
                let (mut sum, mut end) = (0usize, self.idx);
                while sum < want {
                    sum += self.bufs.get(end).ok_or_else(short)?.len;
                    end += 1;
                }
                if sum == want {
                    f(done as u64, &self.bufs[self.idx..end])?;
                    self.idx = end;
                    return Ok(());
                }
            }
            // 头或尾切在某个缓冲区中间：把这一段涉及的缓冲区（含被切开的部分）拼到栈上。
            let mut batch = [IoBuf { ptr: ptr::null_mut(), len: 0 }; BATCH];
            let (mut n, mut bytes) = (0usize, 0usize);
            while bytes < want && n < BATCH {
                let buf = self.bufs.get(self.idx).ok_or_else(short)?;
                let part = (buf.len - self.used).min(want - bytes);
                if part > 0 {
                    batch[n] = IoBuf { ptr: buf.ptr.add(self.used), len: part };
                    n += 1;
                    bytes += part;
                }
                self.advance(buf.len, part);
            }
            f(done as u64, &batch[..n])?;
            done += bytes;
        }
        Ok(())
    }

    /// 把接下来 `len` 字节清零。
    ///
    /// # Safety
    /// 缓冲区必须是有效、可写的内存。
    pub unsafe fn zero(&mut self, len: usize) -> io::Result<()> {
        self.pieces(len, |dst, n, _| ptr::write_bytes(dst, 0, n))
    }

    /// 用 4 字节的图样循环填满接下来 `len` 字节；`phase` 是第一个字节落在图样里的位置。
    ///
    /// # Safety
    /// 缓冲区必须是有效、可写的内存。
    pub unsafe fn fill(&mut self, len: usize, pattern: [u8; 4], phase: usize) -> io::Result<()> {
        if pattern == [pattern[0]; 4] {
            return self.pieces(len, |dst, n, _| ptr::write_bytes(dst, pattern[0], n));
        }
        self.pieces(len, |dst, n, done| {
            for i in 0..n {
                *dst.add(i) = pattern[(phase + done + i) & 3];
            }
        })
    }

    /// 把 `src` 拷进接下来的 `src.len()` 字节。
    ///
    /// # Safety
    /// 缓冲区必须是有效、可写的内存。
    pub unsafe fn copy_from(&mut self, src: &[u8]) -> io::Result<()> {
        self.pieces(src.len(), |dst, n, done| ptr::copy_nonoverlapping(src.as_ptr().add(done), dst, n))
    }

    /// 逐段走过接下来的 `len` 字节。`f` 的参数：这一段的起始指针、长度、它在这 `len` 字节里的偏移。
    unsafe fn pieces(&mut self, len: usize, mut f: impl FnMut(*mut u8, usize, usize)) -> io::Result<()> {
        let mut done = 0usize;
        while done < len {
            let buf = self.bufs.get(self.idx).ok_or_else(short)?;
            let part = (buf.len - self.used).min(len - done);
            if part > 0 {
                f(buf.ptr.add(self.used), part, done);
            }
            self.advance(buf.len, part);
            done += part;
        }
        Ok(())
    }

    #[inline]
    fn advance(&mut self, buf_len: usize, part: usize) {
        self.used += part;
        if self.used == buf_len {
            self.idx += 1;
            self.used = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把一块内存按给定的长度切成若干段缓冲区。
    fn split(mem: &mut [u8], lens: &[usize]) -> Vec<IoBuf> {
        assert_eq!(lens.iter().sum::<usize>(), mem.len());
        let mut at = 0;
        lens.iter()
            .map(|&len| {
                let buf = IoBuf { ptr: mem[at..].as_mut_ptr(), len };
                at += len;
                buf
            })
            .collect()
    }

    #[test]
    fn whole_buffers_are_passed_through_untouched() {
        let mut mem = vec![0u8; 96];
        let bufs = split(&mut mem, &[32, 0, 16, 48]);
        let mut cur = Cursor::new(&bufs);
        let mut seen = Vec::new();
        unsafe {
            cur.take(48, |at, iov| {
                seen.push((at, iov.as_ptr(), iov.len()));
                Ok(())
            })
            .unwrap();
            cur.take(48, |at, iov| {
                seen.push((at, iov.as_ptr(), iov.len()));
                Ok(())
            })
            .unwrap();
        }
        // 两次都应该直接借用原数组里的切片，而不是栈上的副本。
        assert_eq!(seen, vec![(0, bufs.as_ptr(), 3), (0, bufs[3..].as_ptr(), 1)]);
    }

    #[test]
    fn splits_inside_buffers_and_batches_long_lists() {
        // 100 段、每段 3 字节；切分点（7、150）都落在缓冲区中间，中间那段还超过一批的容量。
        let mut mem = vec![0u8; 300];
        let bufs = split(&mut mem, &[3; 100]);
        let mut cur = Cursor::new(&bufs);
        let base = mem.as_mut_ptr();
        for (len, tag) in [(7usize, 1u8), (143, 2), (150, 3)] {
            let mut expect_at = 0u64;
            unsafe {
                cur.take(len, |at, iov| {
                    assert_eq!(at, expect_at, "每批的偏移应当首尾相接");
                    assert!(!iov.is_empty() && iov.len() <= 100);
                    for b in iov {
                        ptr::write_bytes(b.ptr, tag, b.len);
                        expect_at += b.len as u64;
                    }
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(expect_at, len as u64);
        }
        let got = unsafe { std::slice::from_raw_parts(base, 300) };
        assert!(got[..7].iter().all(|&b| b == 1));
        assert!(got[7..150].iter().all(|&b| b == 2));
        assert!(got[150..].iter().all(|&b| b == 3));
        // 缓冲区用完之后再要数据必须报错，而不是越界。
        assert!(unsafe { cur.take(1, |_, _| Ok(())) }.is_err());
    }

    #[test]
    fn fill_keeps_pattern_phase_across_buffers() {
        let mut mem = vec![0xeeu8; 23];
        let bufs = split(&mut mem, &[1, 2, 5, 7, 8]);
        let mut cur = Cursor::new(&bufs);
        unsafe {
            cur.zero(3).unwrap();
            cur.fill(13, [0xa0, 0xa1, 0xa2, 0xa3], 2).unwrap();
            cur.copy_from(b"tail").unwrap();
            cur.fill(3, [0x55; 4], 1).unwrap();
        }
        let base = bufs[0].ptr;
        let got = unsafe { std::slice::from_raw_parts(base, 23) };
        let mut want = vec![0u8; 3];
        want.extend((0..13).map(|i| 0xa0 + ((2 + i) & 3) as u8));
        want.extend_from_slice(b"tail");
        want.extend_from_slice(&[0x55; 3]);
        assert_eq!(got, &want[..]);
    }
}
