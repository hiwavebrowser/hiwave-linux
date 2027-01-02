//! Executable memory allocator (W^X, never RWX).
//!
//! This is the only module in the Striped Gorilla JIT that maps executable memory.
//! On macOS arm64 (Apple Silicon), it allocates `MAP_JIT` pages and toggles per-thread hardware
//! write protection via `pthread_jit_write_protect_np`, followed by `sys_icache_invalidate`.
//! An RAII [`WriteGuard`] ensures the thread is always returned to execute-only (RX) mode,
//! even if a panic unwinds while writing code.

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

/// The most executable memory all arenas of the process may map together. Past it functions stay in the interpreter.
pub const MAX_MAPPED_BYTES: usize = 512 << 20;

/// The most that one arena maps unless it is given another limit. Tabs share the process, so no page may take all of
/// it, but a page of many large scripts should find room for all of its functions.
pub const MAX_ARENA_BYTES: usize = 192 << 20;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod platform {
    use super::{MemError, MAX_ARENA_BYTES, MAX_MAPPED_BYTES};
    use std::ptr;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Default chunk size (1 MiB, multiple of 16 KiB Apple Silicon page size).
    const CHUNK_SIZE: usize = 1 << 20;
    const PAGE: usize = 16 * 1024;
    /// Each function begins at a multiple of this, for optimal Apple Silicon fetch and decode.
    const ALIGN: usize = 16;

    /// The bytes that all chunks of the process have.
    static MAPPED: AtomicUsize = AtomicUsize::new(0);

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

    #[derive(Debug)]
    struct Chunk {
        base: *mut u8,
        len: usize,
    }

    /// Machine code in its place. The memory stays mapped as long as this lives, with or without the arena.
    #[derive(Clone, Debug)]
    pub(crate) struct Code {
        start: *const u8,
        _chunk: Rc<Chunk>,
    }

    impl Code {
        pub(crate) fn start(&self) -> *const u8 {
            self.start
        }
    }

    impl Chunk {
        /// A chunk for `min_bytes` or more, `room` at most.
        fn alloc(min_bytes: usize, room: usize) -> Result<Self, MemError> {
            let len = min_bytes.max(CHUNK_SIZE).checked_next_multiple_of(PAGE).filter(|len| *len <= room);
            let len = len.ok_or(MemError::OutOfMemory)?;
            // Relaxed: the count guards no other memory.
            MAPPED
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |all| {
                    all.checked_add(len).filter(|all| *all <= MAX_MAPPED_BYTES)
                })
                .map_err(|_| MemError::OutOfMemory)?;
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
                MAPPED.fetch_sub(len, Ordering::Relaxed);
                return Err(MemError::OutOfMemory);
            }
            Ok(Chunk { base: ptr.cast::<u8>(), len })
        }

        /// Where `bytes` more would begin and end after `used`, if they fit.
        fn place(&self, used: usize, bytes: usize) -> Option<(usize, usize)> {
            let start = used.checked_next_multiple_of(ALIGN)?;
            let end = start.checked_add(bytes)?;
            (end <= self.len).then_some((start, end))
        }
    }

    impl Drop for Chunk {
        fn drop(&mut self) {
            // SAFETY: `base` and `len` came directly from `libc::mmap` in `Chunk::alloc`, and this
            // chunk is unmapped once, when neither the arena nor any function in it is left.
            unsafe {
                libc::munmap(self.base.cast::<libc::c_void>(), self.len);
            }
            MAPPED.fetch_sub(self.len, Ordering::Relaxed);
        }
    }

    /// Bump-allocated W^X executable code arena owned by a single VM instance.
    pub struct JitArena {
        chunks: Vec<Rc<Chunk>>,
        /// How much of the last chunk is taken.
        used: usize,
        total_bytes: usize,
        limit: usize,
        refused: usize,
    }

    impl Default for JitArena {
        fn default() -> Self {
            Self::with_limit(MAX_ARENA_BYTES)
        }
    }

    impl JitArena {
        pub fn new() -> Self {
            Self::default()
        }

        /// An arena that maps `limit` bytes at most.
        pub fn with_limit(limit: usize) -> Self {
            Self { chunks: Vec::new(), used: 0, total_bytes: 0, limit, refused: 0 }
        }

        /// Total bytes of machine code emitted into this arena.
        pub fn emitted_bytes(&self) -> usize {
            self.total_bytes
        }

        /// How many functions got no memory.
        pub fn refused(&self) -> usize {
            self.refused
        }

        /// Writes `words` (AArch64 instructions) into W^X memory, restores RX protection,
        /// invalidates the instruction cache, and returns the code.
        pub(crate) fn emit(&mut self, words: &[u32]) -> Result<Code, MemError> {
            if words.is_empty() {
                return Err(MemError::EmptyCode);
            }
            let bytes = words.len().checked_mul(4).ok_or(MemError::OutOfMemory)?;
            let place = self.chunks.last().and_then(|chunk| chunk.place(self.used, bytes));
            let (offset, end) = match place {
                Some(place) => place,
                None => {
                    let mapped: usize = self.chunks.iter().map(|chunk| chunk.len).sum();
                    let chunk = Chunk::alloc(bytes, self.limit.saturating_sub(mapped));
                    self.chunks.push(Rc::new(chunk.inspect_err(|_| self.refused += 1)?));
                    (0, bytes)
                }
            };
            let chunk = self.chunks.last().ok_or(MemError::OutOfMemory)?;
            // SAFETY: `offset + bytes == end <= chunk.len` (`Chunk::place`, or a new chunk made for `bytes`),
            // `offset` is 16-byte aligned (and thus 4-byte aligned), and `WriteGuard` enables thread-local write
            // access to this `MAP_JIT` chunk only for the duration of the copy, restoring RX immediately on drop.
            let dst = unsafe { chunk.base.add(offset) };
            {
                let _guard = WriteGuard::enter();
                // SAFETY: `dst` is inside the owned `MAP_JIT` chunk, non-overlapping with `words`,
                // and properly aligned for `u32` copies.
                unsafe {
                    ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), dst, bytes);
                }
            }
            // SAFETY: flush instruction cache for the newly written RX region before execution.
            unsafe {
                sys_icache_invalidate(dst.cast::<libc::c_void>(), bytes);
            }
            let code = Code { start: dst, _chunk: Rc::clone(chunk) };
            self.used = end;
            self.total_bytes += bytes;
            Ok(code)
        }
    }
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod platform {
    use super::{MemError, MAX_ARENA_BYTES, MAX_MAPPED_BYTES};
    use std::ptr;
    use std::rc::Rc;
    use std::sync::atomic::{fence, AtomicUsize, Ordering};

    /// Default chunk size (1 MiB, multiple of 4 KiB / 16 KiB / 64 KiB Linux page sizes).
    const CHUNK_SIZE: usize = 1 << 20;
    /// Align every function entry to 16 bytes for optimal instruction fetch/decode.
    const ALIGN: usize = 16;

    /// The bytes that all chunks of the process have.
    static MAPPED: AtomicUsize = AtomicUsize::new(0);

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

    #[derive(Debug)]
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

    #[derive(Debug)]
    struct Chunk {
        backing: Backing,
        len: usize,
    }

    /// Machine code in its place. The memory stays mapped as long as this lives, with or without the arena.
    #[derive(Clone, Debug)]
    pub(crate) struct Code {
        start: *const u8,
        _chunk: Rc<Chunk>,
    }

    impl Code {
        pub(crate) fn start(&self) -> *const u8 {
            self.start
        }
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

        /// `one_mapping`: as if the file mapped twice could not be had.
        fn alloc(min_bytes: usize, room: usize, one_mapping: bool) -> Result<Self, MemError> {
            let page = page_size();
            let len = min_bytes.max(CHUNK_SIZE).checked_next_multiple_of(page).filter(|len| *len <= room);
            let len = len.ok_or(MemError::OutOfMemory)?;
            MAPPED
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |all| {
                    all.checked_add(len).filter(|all| *all <= MAX_MAPPED_BYTES)
                })
                .map_err(|_| MemError::OutOfMemory)?;
            let dual = if one_mapping { None } else { Self::alloc_dual_memfd(len) };
            let backing = match dual {
                Some(b) => b,
                None => match Self::alloc_mprotect(len) {
                    Ok(b) => b,
                    Err(e) => {
                        MAPPED.fetch_sub(len, Ordering::Relaxed);
                        return Err(e);
                    }
                },
            };
            Ok(Chunk { backing, len })
        }

        /// Where `bytes` more would begin and end after `used`, if they fit.
        fn place(&self, used: usize, bytes: usize) -> Option<(usize, usize)> {
            let start = used.checked_next_multiple_of(ALIGN)?;
            let end = start.checked_add(bytes)?;
            (end <= self.len).then_some((start, end))
        }
    }

    impl Drop for Chunk {
        fn drop(&mut self) {
            // SAFETY: all pointers and `self.len` came directly from `libc::mmap` in `Chunk::alloc`,
            // and this chunk is unmapped once, when neither the arena nor any function in it is left.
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
            MAPPED.fetch_sub(self.len, Ordering::Relaxed);
        }
    }

    /// Bump-allocated W^X executable code arena owned by a single VM instance.
    pub struct JitArena {
        chunks: Vec<Rc<Chunk>>,
        used: usize,
        total_bytes: usize,
        limit: usize,
        refused: usize,
        /// Every chunk is the one mapping that `mprotect` opens for a write. Only a test sets it.
        one_mapping: bool,
    }

    impl Default for JitArena {
        fn default() -> Self {
            Self::with_limit(MAX_ARENA_BYTES)
        }
    }

    impl JitArena {
        pub fn new() -> Self {
            Self::default()
        }

        /// An arena that maps `limit` bytes at most.
        pub fn with_limit(limit: usize) -> Self {
            Self { chunks: Vec::new(), used: 0, total_bytes: 0, limit, refused: 0, one_mapping: false }
        }

        /// An arena on the second way to map its memory, which is otherwise taken only where `memfd_create` fails.
        #[cfg(test)]
        pub(crate) fn with_one_mapping() -> Self {
            Self { one_mapping: true, ..Self::default() }
        }

        /// Total bytes of machine code emitted into this arena.
        pub fn emitted_bytes(&self) -> usize {
            self.total_bytes
        }

        /// How many functions got no memory.
        pub fn refused(&self) -> usize {
            self.refused
        }

        /// Writes machine-code `code` bytes into strict W^X memory, synchronizes instruction
        /// caches, and returns the 16-byte-aligned executable [`Code`] handle.
        pub(crate) fn emit_bytes(&mut self, code: &[u8]) -> Result<Code, MemError> {
            if code.is_empty() {
                return Err(MemError::EmptyCode);
            }
            let bytes = code.len();
            let place = self.chunks.last().and_then(|chunk| chunk.place(self.used, bytes));
            let (offset, end) = match place {
                Some(place) => place,
                None => {
                    let mapped: usize = self.chunks.iter().map(|chunk| chunk.len).sum();
                    let chunk = Chunk::alloc(bytes, self.limit.saturating_sub(mapped), self.one_mapping);
                    self.chunks.push(Rc::new(chunk.inspect_err(|_| self.refused += 1)?));
                    (0, bytes)
                }
            };
            let chunk = self.chunks.last().ok_or(MemError::OutOfMemory)?;
            debug_assert!(offset + bytes == end && end <= chunk.len);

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
                    let _guard = match MprotectGuard::enter(base, chunk.len) {
                        Ok(guard) => guard,
                        Err(e) => {
                            // A function that got no memory, like the others.
                            self.refused += 1;
                            return Err(e);
                        }
                    };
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

            let out = Code { start: rx_entry, _chunk: Rc::clone(chunk) };
            self.used = end;
            self.total_bytes += bytes;
            Ok(out)
        }

        /// Writes `words` (32-bit little-endian instructions, e.g. AArch64) into W^X memory and
        /// returns the executable [`Code`] handle.
        pub(crate) fn emit(&mut self, words: &[u32]) -> Result<Code, MemError> {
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

    /// There is no machine code on this target.
    #[derive(Clone, Debug)]
    pub(crate) enum Code {}

    impl Code {
        pub(crate) fn start(&self) -> *const u8 {
            match *self {}
        }
    }

    #[derive(Default)]
    pub struct JitArena;

    impl JitArena {
        pub fn new() -> Self {
            Self
        }

        pub fn with_limit(_limit: usize) -> Self {
            Self
        }

        pub fn emitted_bytes(&self) -> usize {
            0
        }

        pub fn refused(&self) -> usize {
            0
        }

        pub(crate) fn emit(&mut self, _words: &[u32]) -> Result<Code, MemError> {
            Err(MemError::UnsupportedTarget)
        }
    }
}

pub(crate) use platform::Code;
pub use platform::JitArena;

#[cfg(all(test, any(all(target_os = "macos", target_arch = "aarch64"), all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
mod tests {
    use super::*;

    #[test]
    fn an_arena_takes_its_share_and_leaves_the_rest() {
        const { assert!(MAX_ARENA_BYTES < MAX_MAPPED_BYTES) };
        // A mebibyte of `nop`: each has a chunk of its own.
        let words = vec![0xd503_201f_u32; (1 << 20) / 4];
        let mut arena = JitArena::new();
        let taken = std::iter::from_fn(|| arena.emit(&words).ok()).count();
        assert_eq!(taken, MAX_ARENA_BYTES >> 20);
        assert_eq!(arena.emit(&words[..1]).err(), Some(MemError::OutOfMemory));
        assert_eq!(arena.refused(), 2);
        assert!(JitArena::new().emit(&words).is_ok(), "another arena has room");
    }
}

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

        let handle = arena.emit_bytes(code).expect("emit succeeds");
        let entry = handle.start();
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

    /// The second way to map the arena, which the first never leaves a turn on a machine with `memfd_create`: two
    /// functions in one chunk, each written while the chunk is not executable, both run afterwards.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn the_one_mapping_arena_runs_what_it_is_given_and_is_never_writable_at_rest() {
        let mut arena = JitArena::with_one_mapping();
        let first = arena.emit_bytes(&[0xB8, 0x2A, 0x00, 0x00, 0x00, 0xC3]).expect("mov eax, 42; ret");
        let second = arena.emit_bytes(&[0xB8, 0x07, 0x00, 0x00, 0x00, 0xC3]).expect("mov eax, 7; ret");
        assert_eq!(arena.refused(), 0);
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        for entry in [first.start() as usize, second.start() as usize] {
            let perms: Vec<&str> = maps
                .lines()
                .filter_map(|line| {
                    let mut parts = line.split_whitespace();
                    let (lo, hi) = parts.next()?.split_once('-')?;
                    let perms = parts.next()?;
                    let inside = usize::from_str_radix(lo, 16).ok()? <= entry && entry < usize::from_str_radix(hi, 16).ok()?;
                    inside.then_some(perms)
                })
                .collect();
            assert_eq!(perms, ["r-xp"], "one private mapping, executable and not writable");
        }
        // SAFETY: each is a whole C function of no arguments that returns a `u32`, in memory the handles keep mapped.
        let run = |code: &Code| unsafe { std::mem::transmute::<*const u8, extern "C" fn() -> u32>(code.start())() };
        assert_eq!((run(&first), run(&second)), (42, 7));
        drop(arena);
        assert_eq!(run(&first), 42, "the code outlives its arena");
    }

    #[test]
    fn linux_jit_arena_empty_code_is_rejected() {
        let mut arena = JitArena::new();
        assert_eq!(arena.emit_bytes(&[]).err(), Some(MemError::EmptyCode));
        assert_eq!(arena.emit(&[]).err(), Some(MemError::EmptyCode));
    }
}
