//! Executable memory allocator (W^X, never RWX).
//!
//! This is the only module in the Striped Gorilla JIT that maps executable memory.
//! - On macOS arm64 (Apple Silicon), it allocates `MAP_JIT` pages and toggles per-thread hardware
//!   write protection via `pthread_jit_write_protect_np`, followed by `sys_icache_invalidate`.
//! - On Linux (x86_64 and aarch64), it uses dual-mapped anonymous `memfd_create` chunks: one
//!   `PROT_READ | PROT_WRITE` view for code emission and one `PROT_READ | PROT_EXEC` view for
//!   execution (never RWX). If `memfd_create` is unavailable in a restricted sandbox, it falls
//!   back to an anonymous mapping toggled between RW and RX via an RAII `mprotect` guard.
//!   On Linux aarch64, instruction and data caches are synchronized after each emit.

use std::fmt;

/// Allocation / compilation failure from the JIT memory arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemError {
    UnsupportedTarget,
    OutOfMemory,
    EmptyCode,
}

impl fmt::Display for MemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MemError::UnsupportedTarget => write!(f, "JIT executable memory is not supported on this target"),
            MemError::OutOfMemory => write!(f, "failed to map executable JIT memory"),
            MemError::EmptyCode => write!(f, "cannot emit empty machine code buffer"),
        }
    }
}

impl std::error::Error for MemError {}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod platform {
    use super::MemError;
    use std::ptr;

    /// Default chunk size (1 MiB, multiple of 16 KiB Apple Silicon page size).
    const CHUNK_SIZE: usize = 1 << 20;

    extern "C" {
        fn pthread_jit_write_protect_np(enabled: libc::c_int);
        fn sys_icache_invalidate(start: *mut libc::c_void, len: libc::size_t);
    }

    /// RAII guard that disables JIT write protection (enabling RW, disabling X) for the current
    /// thread on creation and restores RX (`enabled = 1`) on drop.
    struct WriteGuard;

    impl WriteGuard {
        #[inline]
        fn enter() -> Self {
            // SAFETY: `pthread_jit_write_protect_np(0)` is a thread-local macOS arm64 syscall/APRR
            // toggle allowing writes to `MAP_JIT` pages on this thread only.
            unsafe { pthread_jit_write_protect_np(0) };
            WriteGuard
        }
    }

    impl Drop for WriteGuard {
        #[inline]
        fn drop(&mut self) {
            // SAFETY: restores thread-local APRR protection to execute-only (RX) before any
            // generated code can be invoked.
            unsafe { pthread_jit_write_protect_np(1) };
        }
    }

    struct Chunk {
        base: *mut u8,
        len: usize,
        used: usize,
    }

    impl Chunk {
        fn alloc(min_bytes: usize) -> Result<Self, MemError> {
            let page = 16 * 1024;
            let len = min_bytes.max(CHUNK_SIZE).div_ceil(page) * page;
            // SAFETY: anonymous `MAP_JIT` mapping with `PROT_READ | PROT_WRITE | PROT_EXEC` is the
            // documented macOS arm64 contract; hardware APRR enforces strict W^X at all times via
            // `pthread_jit_write_protect_np`.
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED || ptr.is_null() {
                return Err(MemError::OutOfMemory);
            }
            Ok(Chunk { base: ptr.cast::<u8>(), len, used: 0 })
        }
    }

    impl Drop for Chunk {
        fn drop(&mut self) {
            // SAFETY: `base` and `len` came directly from `libc::mmap` in `Chunk::alloc`, and this
            // chunk is unmapped once when the owning `JitArena` is dropped (no code runs after).
            unsafe {
                libc::munmap(self.base.cast::<libc::c_void>(), self.len);
            }
        }
    }

    /// Bump-allocated W^X executable code arena owned by a single VM instance.
    #[derive(Default)]
    pub struct JitArena {
        chunks: Vec<Chunk>,
        total_bytes: usize,
    }

    impl JitArena {
        pub fn new() -> Self {
            Self::default()
        }

        /// Total bytes of machine code emitted into this arena.
        pub fn emitted_bytes(&self) -> usize {
            self.total_bytes
        }

        /// Writes raw machine-code bytes into W^X memory, restores RX protection, invalidates
        /// the instruction cache, and returns the immutable 16-byte-aligned entry pointer.
        pub fn emit_bytes(&mut self, code: &[u8]) -> Result<*const u8, MemError> {
            if code.is_empty() {
                return Err(MemError::EmptyCode);
            }
            let bytes = code.len();
            let align_up = |n: usize| (n + 15) & !15;
            let need_new = self
                .chunks
                .last()
                .is_none_or(|c| align_up(c.used).saturating_add(bytes) > c.len);
            if need_new {
                self.chunks.push(Chunk::alloc(bytes)?);
            }
            let chunk = self.chunks.last_mut().expect("chunk just pushed");
            let offset = align_up(chunk.used);
            debug_assert!(offset + bytes <= chunk.len);
            // SAFETY: `offset + bytes <= chunk.len`, `offset` is 16-byte aligned, and `WriteGuard`
            // enables thread-local write access only for the duration of the copy.
            let dst = unsafe { chunk.base.add(offset) };
            {
                let _guard = WriteGuard::enter();
                // SAFETY: `dst` is inside the owned `MAP_JIT` chunk and non-overlapping with `code`.
                unsafe {
                    ptr::copy_nonoverlapping(code.as_ptr(), dst, bytes);
                }
            }
            // SAFETY: flush instruction cache for the newly written RX region before execution.
            unsafe {
                sys_icache_invalidate(dst.cast::<libc::c_void>(), bytes);
            }
            chunk.used = offset + bytes;
            self.total_bytes += bytes;
            Ok(dst as *const u8)
        }

        /// Writes `words` (AArch64 instructions) into W^X memory, restores RX protection,
        /// invalidates the instruction cache, and returns the immutable entry pointer.
        pub fn emit(&mut self, words: &[u32]) -> Result<*const u8, MemError> {
            let bytes = words.len().checked_mul(4).ok_or(MemError::OutOfMemory)?;
            if bytes == 0 {
                return Err(MemError::EmptyCode);
            }
            // SAFETY: `words` is a valid slice of `u32` (little-endian on aarch64); reinterpreting
            // as immutable bytes of length `words.len() * 4` is sound.
            let raw = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), bytes) };
            self.emit_bytes(raw)
        }
    }
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod platform {
    use super::MemError;
    use std::ptr;
    use std::sync::atomic::{fence, Ordering};

    /// Default chunk size (1 MiB, multiple of 4 KiB / 16 KiB / 64 KiB Linux page sizes).
    const CHUNK_SIZE: usize = 1 << 20;

    fn page_size() -> usize {
        // SAFETY: `sysconf(_SC_PAGESIZE)` is a standard POSIX query with no preconditions.
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ps > 0 { ps as usize } else { 4096 }
    }

    /// Synchronize data and instruction caches for newly written code on Linux.
    ///
    /// On `x86_64`, hardware maintains instruction/data cache coherence; a release fence guarantees
    /// store visibility before indirect jump/call into the RX view.
    /// On `aarch64`, explicit `dc cvau` + `ic ivau` + barriers are required by the architecture.
    #[inline]
    unsafe fn sync_icache(rx_start: *const u8, len: usize) {
        fence(Ordering::Release);
        #[cfg(target_arch = "x86_64")]
        {
            let _ = (rx_start, len);
        }
        #[cfg(target_arch = "aarch64")]
        {
            if len == 0 {
                return;
            }
            let ctr: usize;
            // SAFETY: `ctr_el0` is readable from EL0 on Linux aarch64 and reports min D/I cache line sizes.
            unsafe {
                std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
            }
            let dline = 4usize << ((ctr >> 16) & 0xF);
            let iline = 4usize << (ctr & 0xF);
            let start = rx_start as usize;
            let end = start.saturating_add(len);

            let mut addr = start & !(dline - 1);
            while addr < end {
                // SAFETY: `rx_start..rx_start+len` is mapped readable executable memory.
                unsafe {
                    std::arch::asm!("dc cvau, {}", in(reg) addr, options(nostack, preserves_flags));
                }
                addr += dline;
            }
            unsafe {
                std::arch::asm!("dsb ish", options(nostack, preserves_flags));
            }
            let mut addr = start & !(iline - 1);
            while addr < end {
                // SAFETY: invalidates instruction cache lines covering the newly emitted code.
                unsafe {
                    std::arch::asm!("ic ivau, {}", in(reg) addr, options(nostack, preserves_flags));
                }
                addr += iline;
            }
            unsafe {
                std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
            }
        }
    }

    enum Backing {
        /// Dual-mapped anonymous `memfd_create`: `rw_base` is `PROT_READ | PROT_WRITE`,
        /// `rx_base` is `PROT_READ | PROT_EXEC`. Neither mapping is ever RWX.
        DualMemfd { rw_base: *mut u8, rx_base: *const u8 },
        /// Fallback anonymous mapping kept `PROT_READ | PROT_EXEC` at rest and temporarily
        /// switched to `PROT_READ | PROT_WRITE` inside an RAII guard during copies. Never RWX.
        SingleMprotect { base: *mut u8 },
    }

    struct MprotectGuard {
        base: *mut u8,
        len: usize,
    }

    impl MprotectGuard {
        fn enter(base: *mut u8, len: usize) -> Result<Self, MemError> {
            // SAFETY: `base..base+len` is an owned anonymous page-aligned mapping. Switching to RW
            // removes execute permission (strict W^X).
            let rc = unsafe {
                libc::mprotect(base.cast::<libc::c_void>(), len, libc::PROT_READ | libc::PROT_WRITE)
            };
            if rc != 0 {
                return Err(MemError::OutOfMemory);
            }
            Ok(Self { base, len })
        }
    }

    impl Drop for MprotectGuard {
        fn drop(&mut self) {
            // SAFETY: unconditionally restores RX (removing write permission) even on panic unwind.
            unsafe {
                let _ = libc::mprotect(
                    self.base.cast::<libc::c_void>(),
                    self.len,
                    libc::PROT_READ | libc::PROT_EXEC,
                );
            }
        }
    }

    struct Chunk {
        backing: Backing,
        len: usize,
        used: usize,
    }

    impl Chunk {
        fn alloc_dual_memfd(len: usize) -> Option<Backing> {
            let name = c"sg-jit";
            // SAFETY: `SYS_memfd_create` creates an anonymous in-memory fd with `MFD_CLOEXEC`.
            let fd = unsafe {
                libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC) as libc::c_int
            };
            if fd < 0 {
                return None;
            }
            // SAFETY: `fd` is a freshly created memfd owned by this function.
            let sized = unsafe { libc::ftruncate(fd, len as libc::off_t) };
            if sized != 0 {
                unsafe { libc::close(fd) };
                return None;
            }
            // SAFETY: maps writable view (`PROT_READ | PROT_WRITE`, `MAP_SHARED`) of `fd`.
            let rw = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            if rw == libc::MAP_FAILED || rw.is_null() {
                unsafe { libc::close(fd) };
                return None;
            }
            // SAFETY: maps executable view (`PROT_READ | PROT_EXEC`, `MAP_SHARED`) of the same `fd`.
            let rx = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_EXEC,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            // Close the fd immediately; the kernel keeps the backing pages alive until both
            // mappings are unmapped in `Chunk::drop`.
            unsafe { libc::close(fd) };
            if rx == libc::MAP_FAILED || rx.is_null() {
                unsafe { libc::munmap(rw, len) };
                return None;
            }
            Some(Backing::DualMemfd { rw_base: rw.cast::<u8>(), rx_base: rx.cast::<u8>() })
        }

        fn alloc_mprotect(len: usize) -> Result<Backing, MemError> {
            // SAFETY: anonymous private mapping, initially RX (never RWX).
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_EXEC,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED || ptr.is_null() {
                return Err(MemError::OutOfMemory);
            }
            Ok(Backing::SingleMprotect { base: ptr.cast::<u8>() })
        }

        fn alloc(min_bytes: usize) -> Result<Self, MemError> {
            let page = page_size();
            let len = min_bytes.max(CHUNK_SIZE).div_ceil(page) * page;
            let backing = match Self::alloc_dual_memfd(len) {
                Some(b) => b,
                None => Self::alloc_mprotect(len)?,
            };
            Ok(Chunk { backing, len, used: 0 })
        }
    }

    impl Drop for Chunk {
        fn drop(&mut self) {
            // SAFETY: all pointers and `self.len` came directly from `libc::mmap` in `Chunk::alloc`,
            // and no JIT code executes after the owning `JitArena` is dropped.
            unsafe {
                match self.backing {
                    Backing::DualMemfd { rw_base, rx_base } => {
                        libc::munmap(rx_base.cast_mut().cast::<libc::c_void>(), self.len);
                        libc::munmap(rw_base.cast::<libc::c_void>(), self.len);
                    }
                    Backing::SingleMprotect { base } => {
                        libc::munmap(base.cast::<libc::c_void>(), self.len);
                    }
                }
            }
        }
    }

    /// Bump-allocated W^X executable code arena owned by a single VM instance.
    #[derive(Default)]
    pub struct JitArena {
        chunks: Vec<Chunk>,
        total_bytes: usize,
    }

    impl JitArena {
        pub fn new() -> Self {
            Self::default()
        }

        /// Total bytes of machine code emitted into this arena.
        pub fn emitted_bytes(&self) -> usize {
            self.total_bytes
        }

        /// Writes machine-code `code` bytes into strict W^X memory, synchronizes instruction
        /// caches, and returns the immutable 16-byte-aligned executable entry pointer.
        pub fn emit_bytes(&mut self, code: &[u8]) -> Result<*const u8, MemError> {
            if code.is_empty() {
                return Err(MemError::EmptyCode);
            }
            let bytes = code.len();
            // Align every function entry to 16 bytes for optimal instruction fetch/decode.
            let align_up = |n: usize| (n + 15) & !15;
            let need_new = self
                .chunks
                .last()
                .is_none_or(|c| align_up(c.used).saturating_add(bytes) > c.len);
            if need_new {
                self.chunks.push(Chunk::alloc(bytes)?);
            }
            let chunk = self.chunks.last_mut().expect("chunk just pushed");
            let offset = align_up(chunk.used);
            debug_assert!(offset + bytes <= chunk.len);

            let rx_entry = match chunk.backing {
                Backing::DualMemfd { rw_base, rx_base } => {
                    // SAFETY: `offset + bytes <= chunk.len`; `rw_base` is mapped `PROT_READ | PROT_WRITE`
                    // and shares physical pages with `rx_base` (`PROT_READ | PROT_EXEC`).
                    unsafe {
                        ptr::copy_nonoverlapping(code.as_ptr(), rw_base.add(offset), bytes);
                        let rx = rx_base.add(offset);
                        sync_icache(rx, bytes);
                        rx
                    }
                }
                Backing::SingleMprotect { base } => {
                    let _guard = MprotectGuard::enter(base, chunk.len)?;
                    // SAFETY: `_guard` holds the chunk as `PROT_READ | PROT_WRITE` and restores
                    // `PROT_READ | PROT_EXEC` on drop.
                    let rx = unsafe {
                        let dst = base.add(offset);
                        ptr::copy_nonoverlapping(code.as_ptr(), dst, bytes);
                        dst as *const u8
                    };
                    drop(_guard);
                    // SAFETY: chunk is now RX; sync instruction cache before returning entry pointer.
                    unsafe { sync_icache(rx, bytes) };
                    rx
                }
            };

            chunk.used = offset + bytes;
            self.total_bytes += bytes;
            Ok(rx_entry)
        }

        /// Writes `words` (32-bit little-endian instructions, e.g. AArch64) into W^X memory and
        /// returns the immutable executable entry pointer.
        pub fn emit(&mut self, words: &[u32]) -> Result<*const u8, MemError> {
            let bytes = words.len().checked_mul(4).ok_or(MemError::OutOfMemory)?;
            if bytes == 0 {
                return Err(MemError::EmptyCode);
            }
            // SAFETY: `words` is a valid slice of `u32` (little-endian on Linux x86_64/aarch64).
            let raw = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), bytes) };
            self.emit_bytes(raw)
        }
    }
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))
)))]
mod platform {
    use super::MemError;

    #[derive(Default)]
    pub struct JitArena;

    impl JitArena {
        pub fn new() -> Self {
            Self
        }

        pub fn emitted_bytes(&self) -> usize {
            0
        }

        pub fn emit_bytes(&mut self, _code: &[u8]) -> Result<*const u8, MemError> {
            Err(MemError::UnsupportedTarget)
        }

        pub fn emit(&mut self, _words: &[u32]) -> Result<*const u8, MemError> {
            Err(MemError::UnsupportedTarget)
        }
    }
}

pub use platform::JitArena;

#[cfg(all(test, target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod linux_wx_tests {
    use super::*;

    #[test]
    fn linux_jit_arena_never_creates_rwx_mappings() {
        let mut arena = JitArena::new();
        // Simple `ret` instruction on x86_64 (0xC3) or aarch64 (0xD65F03C0).
        #[cfg(target_arch = "x86_64")]
        let code: &[u8] = &[0xB8, 0x2A, 0x00, 0x00, 0x00, 0xC3]; // mov eax, 42; ret
        #[cfg(target_arch = "aarch64")]
        let code: &[u8] = &[0x40, 0x05, 0x80, 0x52, 0xC0, 0x03, 0x5F, 0xD6]; // mov w0, #42; ret

        let entry = arena.emit_bytes(code).expect("emit succeeds");
        assert!(arena.emitted_bytes() >= code.len());
        let addr = entry as usize;

        // Inspect /proc/self/maps and assert the page containing `entry` is strictly r-x (never rwx).
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        let mut found = false;
        for line in maps.lines() {
            let mut parts = line.split_whitespace();
            let Some(range) = parts.next() else { continue };
            let Some(perms) = parts.next() else { continue };
            let Some((lo, hi)) = range.split_once('-') else { continue };
            let (Ok(lo), Ok(hi)) = (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16)) else {
                continue;
            };
            if addr >= lo && addr < hi {
                found = true;
                assert!(perms.starts_with("r-x"), "JIT entry page must be r-x (W^X), got {perms} in {line}");
                assert!(!perms.contains('w'), "JIT entry page must never be writable: {line}");
            }
        }
        assert!(found, "could not locate JIT entry {addr:#x} in /proc/self/maps");

        // SAFETY: `code` is a valid C-ABI function returning 42.
        let f: extern "C" fn() -> u32 = unsafe { std::mem::transmute(entry) };
        assert_eq!(f(), 42);
    }

    #[test]
    fn linux_jit_arena_empty_code_is_rejected() {
        let mut arena = JitArena::new();
        assert_eq!(arena.emit_bytes(&[]), Err(MemError::EmptyCode));
        assert_eq!(arena.emit(&[]), Err(MemError::EmptyCode));
    }
}
