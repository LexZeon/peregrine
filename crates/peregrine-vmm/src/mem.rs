//! 客户机物理内存。
//!
//! 一段连续的匿名映射，按需由主机分页（不预先占用物理内存），整块映射进客户机。
//! 设备通过 [`GuestMemory`] 直接读写这块内存：零拷贝、无锁。客户机可能同时在改同一块内存，
//! 所以所有访问都走原始指针拷贝，不向外借出 `&[u8]` / `&mut [u8]`。

use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum MemError {
    #[error("分配 {0} 字节客户机内存失败: {1}")]
    Alloc(usize, std::io::Error),
    #[error("客户机地址越界: {addr:#x}+{len:#x}")]
    OutOfBounds { addr: u64, len: usize },
}

struct Region {
    base: u64,
    len: usize,
    host: *mut u8,
}

// 这块内存本来就是和客户机共享的，并发访问的正确性由 virtio 协议保证。
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Drop for Region {
    fn drop(&mut self) {
        unsafe { os::free(self.host, self.len) };
    }
}

/// 可以随意克隆、跨线程共享的客户机内存句柄。
#[derive(Clone)]
pub struct GuestMemory {
    region: Arc<Region>,
}

/// 可以按字节原样拷贝的类型（virtio 的各种头部结构）。
///
/// # Safety
/// 实现者必须是 `#[repr(C)]`、没有填充字节、任何位模式都合法。
pub unsafe trait Pod: Copy + 'static {}
unsafe impl Pod for u8 {}
unsafe impl Pod for u16 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}

impl GuestMemory {
    /// 分配 `len` 字节（向上取整到主机页），放在客户机物理地址 `base`。
    pub fn new(base: u64, len: usize) -> Result<GuestMemory, MemError> {
        let page = os::page_size();
        let len = len.div_ceil(page) * page;
        let host = os::alloc(len).map_err(|e| MemError::Alloc(len, e))?;
        Ok(GuestMemory { region: Arc::new(Region { base, len, host }) })
    }

    pub fn base(&self) -> u64 {
        self.region.base
    }

    pub fn len(&self) -> usize {
        self.region.len
    }

    pub fn is_empty(&self) -> bool {
        self.region.len == 0
    }

    /// 客户机内存末尾（不含）。
    pub fn end(&self) -> u64 {
        self.region.base + self.region.len as u64
    }

    pub fn host_ptr(&self) -> *mut u8 {
        self.region.host
    }

    /// 把客户机地址区间翻译成主机指针；越界返回错误。
    #[inline]
    pub fn ptr(&self, addr: u64, len: usize) -> Result<*mut u8, MemError> {
        let off = addr.wrapping_sub(self.region.base);
        if addr < self.region.base
            || off > self.region.len as u64
            || len as u64 > self.region.len as u64 - off
        {
            return Err(MemError::OutOfBounds { addr, len });
        }
        Ok(unsafe { self.region.host.add(off as usize) })
    }

    #[inline]
    pub fn read(&self, addr: u64, buf: &mut [u8]) -> Result<(), MemError> {
        let src = self.ptr(addr, buf.len())?;
        unsafe { std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }

    #[inline]
    pub fn write(&self, addr: u64, buf: &[u8]) -> Result<(), MemError> {
        let dst = self.ptr(addr, buf.len())?;
        unsafe { std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, buf.len()) };
        Ok(())
    }

    #[inline]
    pub fn read_obj<T: Pod>(&self, addr: u64) -> Result<T, MemError> {
        let src = self.ptr(addr, std::mem::size_of::<T>())?;
        Ok(unsafe { std::ptr::read_unaligned(src.cast::<T>()) })
    }

    #[inline]
    pub fn write_obj<T: Pod>(&self, addr: u64, value: T) -> Result<(), MemError> {
        let dst = self.ptr(addr, std::mem::size_of::<T>())?;
        unsafe { std::ptr::write_unaligned(dst.cast::<T>(), value) };
        Ok(())
    }

    pub fn fill(&self, addr: u64, len: usize, byte: u8) -> Result<(), MemError> {
        let dst = self.ptr(addr, len)?;
        unsafe { std::ptr::write_bytes(dst, byte, len) };
        Ok(())
    }
}

#[cfg(unix)]
mod os {
    pub fn page_size() -> usize {
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
    }

    pub fn alloc(len: usize) -> std::io::Result<*mut u8> {
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(p.cast())
    }

    pub unsafe fn free(ptr: *mut u8, len: usize) {
        libc::munmap(ptr.cast(), len);
    }
}

#[cfg(windows)]
mod os {
    use windows_sys::Win32::System::Memory::{
        VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
    };

    pub fn page_size() -> usize {
        // WHPX 按 4K 映射；VirtualAlloc 的分配粒度是 64K，天然满足。
        0x1000
    }

    pub fn alloc(len: usize) -> std::io::Result<*mut u8> {
        // 提交但不触碰：Windows 按需清零分页，只占用提交额度，不占物理内存。
        let p = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if p.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(p.cast())
    }

    pub unsafe fn free(ptr: *mut u8, _len: usize) {
        VirtualFree(ptr.cast(), 0, MEM_RELEASE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_write_roundtrip() {
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        mem.write(0x4000_0100, b"peregrine").unwrap();
        let mut buf = [0u8; 9];
        mem.read(0x4000_0100, &mut buf).unwrap();
        assert_eq!(&buf, b"peregrine");
        mem.write_obj(0x4000_0200, 0xdead_beef_u32).unwrap();
        assert_eq!(mem.read_obj::<u32>(0x4000_0200).unwrap(), 0xdead_beef);
    }

    #[test]
    fn bounds_are_checked() {
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        assert!(mem.ptr(0x3fff_ffff, 1).is_err());
        assert!(mem.ptr(mem.end(), 1).is_err());
        assert!(mem.ptr(mem.end() - 1, 2).is_err());
        assert!(mem.ptr(mem.end() - 1, 1).is_ok());
        assert!(mem.ptr(mem.end(), 0).is_ok());
        assert!(mem.ptr(u64::MAX, 2).is_err());
    }
}
