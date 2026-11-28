//! The title's code that faults on guarded memory with stores that leave the bytes as they were
//! (`VICTORY_SAME_SITE`): such a store is patched, in the title's code, to compare first and
//! store only when the bytes differ. A store that changes nothing then never faults, so no block
//! is opened, no other view of its page is told as written, and no copy takes the page again.
//!
//! Batch 54 (`VICTORY_COPY_WHY=1`, downtown): 296 of 566 opening faults a frame were stores
//! leaving the bytes as they were, and four places in the title's code made ~14 MB a frame of
//! re-taken pages that held what they held. `VICTORY_SAME_STORE=1` stepped over such stores one
//! fault at a time and lost (1,490 stepped over a frame: the block stays guarded, so every later
//! store into it faults again). Here the fault goes away.
//!
//! What is patched (anything else is refused, and counted by why): at a place whose stores
//! faulted [`after`] times (64) leaving the bytes as they were, with at most one in ten changing
//! them, one of these, 5 bytes long or more, its first 5 bytes inside 16 aligned ones, its memory
//! operand neither RIP-relative nor (for the moves) based on RSP, with no lock or repeat prefix:
//! - `mov r/m, reg` (88, 89) and `mov r/m, imm` (C6 /0, C7 /0), any size, segment and operand
//!   or address size prefix: the stub keeps the flags (`pushfq`, `cmp` the same operands,
//!   `popfq`; the title is Windows x64 code run on the host's own threads and stacks, where
//!   nothing lives below RSP, so the 8 bytes `pushfq` puts there are free), and does the
//!   original instruction only if the compare found other bytes;
//! - `or r/m8, imm8` (80 /1) with one bit: the stub `test`s the bit; set, it leaves the flags as
//!   the `or` would (`test r/m8, FFh`: SF, ZF, PF of the byte, OF = CF = 0; AF is undefined
//!   after both), else it does the original `or`.
//! The site's first 5 bytes become `jmp stub` (one 16-byte compare-exchange, so a thread
//! fetching them sees the old bytes or the new); the stub jumps back behind the instruction.
//! The instruction's other bytes are never run again while patched: a thread is only ever at
//! the start of an instruction, and compiled code does not jump into the middle of one. Stores
//! shorter than 5 bytes are refused (borrowing the next instruction's bytes is unsafe while a
//! thread may stand at its start).
//!
//! Threads: the compare and the store are not one step. Between them another thread may write
//! the same bytes. If the compare found them equal and the store is left out, the result is that
//! of the title's store happening first and the other thread's after it: an order the two
//! racing stores may take on the console too (they are not ordered unless the title orders them,
//! and then the other writer cannot run between them). If the compare found them different, the
//! original instruction runs as it would have. A store of the value already there is invisible
//! to every reader, so leaving it out changes no value any thread reads; it only stops this
//! store being a write (which is the point: no write fault, no write-watch bit).
//!
//! The switch, `VICTORY_SAME_SITE`, is read through `crate::flip::Pair`: unset or 0 under both
//! arms, nothing is counted or patched (the launch-time off). Under arm 1 places are patched as
//! they qualify. Patched places follow the arm: the line's thread puts the original bytes back
//! when the arm in force is 0 and the jump again when it is 1 (a stub, once made, stays; a
//! thread inside it goes back to the title's code either way), so a flip launch compares the
//! code with and without the patches.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

fn pair() -> &'static crate::flip::Pair {
    static PAIR: crate::flip::Pair = crate::flip::Pair::new("VICTORY_SAME_SITE");
    &PAIR
}

/// Faults with a store leaving the bytes as they were before a place is patched
/// (`VICTORY_SAME_SITE_AFTER`, 64; launch-time, read on the line's thread).
fn after() -> u64 {
    static AFTER: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *AFTER.get_or_init(|| {
        std::env::var("VICTORY_SAME_SITE_AFTER")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(64)
            .max(1)
    })
}
static AFTER_NOW: AtomicU64 = AtomicU64::new(64);

/// Either arm asks for it (set by [`line`] after the pair was read on its thread: the fault
/// handler reads the pair only then).
static READY: AtomicBool = AtomicBool::new(false);

/// Why a place is not patched.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refuse {
    Short = 1,
    Unreadable = 2,
    RipRelative = 3,
    RspBase = 4,
    Locked = 5,
    Repeat = 6,
    Form = 7,
    Bits = 8,
    Mixed = 9,
    NotTitle = 10,
    NoRoom = 11,
    Failed = 12,
}
const REFUSALS: [&str; 13] = [
    "",
    "shorter than 5 bytes",
    "code not readable",
    "rip-relative",
    "rsp-based move",
    "locked",
    "repeat prefix",
    "not a plain move or or",
    "or of more than one bit",
    "changes the bytes too often",
    "not the title's image",
    "no room for stubs",
    "patch not made",
];
static REFUSED: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];

/// What a stored instruction is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// `mov r/m, reg`.
    MovReg,
    /// `mov r/m, imm`.
    MovImm,
    /// `or r/m8, imm8` of one bit.
    OrBit,
}

/// Where the parts of an accepted instruction lie.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Form {
    pub(crate) kind: Kind,
    /// The opcode's index (prefixes and REX before it).
    pub(crate) op: usize,
    /// The ModRM byte's index; the memory operand runs to `imm`.
    pub(crate) modrm: usize,
    /// The immediate's index and length (0 for `MovReg`).
    pub(crate) imm: usize,
    pub(crate) imm_len: usize,
    pub(crate) len: usize,
}

/// The instruction at the start of `code`, if it is one [`stub`] can do.
pub(crate) fn parse(code: &[u8]) -> Result<Form, Refuse> {
    let mut at = 0;
    let (mut narrow, mut rex) = (false, 0u8);
    loop {
        match *code.get(at).ok_or(Refuse::Form)? {
            0xf0 => return Err(Refuse::Locked),
            0xf2 | 0xf3 => return Err(Refuse::Repeat),
            0x66 => narrow = true,
            0x67 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65 => {}
            _ => break,
        }
        at += 1;
    }
    if let Some(&b) = code.get(at)
        && b & 0xf0 == 0x40
    {
        rex = b;
        at += 1;
    }
    let op = at;
    let opcode = *code.get(op).ok_or(Refuse::Form)?;
    let modrm_at = op + 1;
    let modrm = *code.get(modrm_at).ok_or(Refuse::Form)?;
    let (md, reg, rm) = (modrm >> 6, (modrm >> 3) & 7, modrm & 7);
    let wide = rex & 8 != 0;
    let (kind, imm_len) = match (opcode, reg) {
        (0x88 | 0x89, _) => (Kind::MovReg, 0),
        (0xc6, 0) => (Kind::MovImm, 1),
        (0xc7, 0) => (Kind::MovImm, if narrow && !wide { 2 } else { 4 }),
        (0x80, 1) => (Kind::OrBit, 1),
        _ => return Err(Refuse::Form),
    };
    if md == 3 {
        // A register: no store.
        return Err(Refuse::Form);
    }
    let mut end = modrm_at + 1;
    let mut rsp = false;
    if rm == 4 {
        let sib = *code.get(end).ok_or(Refuse::Form)?;
        end += 1;
        let base = sib & 7;
        rsp = base == 4 && rex & 1 == 0;
        if base == 5 && md == 0 {
            end += 4;
        }
    } else if rm == 5 && md == 0 {
        return Err(Refuse::RipRelative);
    }
    end += match md {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    let imm = end;
    let len = imm + imm_len;
    if len > code.len() {
        return Err(Refuse::Form);
    }
    if kind == Kind::OrBit && code[imm].count_ones() != 1 {
        return Err(Refuse::Bits);
    }
    if rsp && kind != Kind::OrBit {
        return Err(Refuse::RspBase);
    }
    if len < 5 {
        return Err(Refuse::Short);
    }
    Ok(Form {
        kind,
        op,
        modrm: modrm_at,
        imm,
        imm_len,
        len,
    })
}

/// `jmp rel32` from `at` to `to`, if it reaches.
fn jump(at: usize, to: usize) -> Option<[u8; 5]> {
    let rel = i32::try_from(to as i64 - (at as i64 + 5)).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xe9, a, b, c, d])
}

/// The stub, to be put at `stub`, for the instruction `code` (as [`parse`] read it as `f`) at
/// `site`: it ends in a jump back behind the instruction.
pub(crate) fn stub(code: &[u8], f: &Form, site: usize, stub: usize) -> Option<Vec<u8>> {
    let back = site + f.len;
    let prefixes = &code[..f.op];
    let operand = &code[f.modrm + 1..f.imm];
    let original = &code[..f.len];
    let mut s = Vec::with_capacity(64);
    // An instruction on the same operand: `op`, ModRM with `reg`, its SIB and displacement, `imm`.
    let same_operand = |s: &mut Vec<u8>, op: u8, reg: Option<u8>, imm: &[u8]| {
        s.extend_from_slice(prefixes);
        s.push(op);
        let modrm = code[f.modrm];
        s.push(reg.map_or(modrm, |r| modrm & !0x38 | r << 3));
        s.extend_from_slice(operand);
        s.extend_from_slice(imm);
    };
    let back_from = |s: &mut Vec<u8>| -> Option<()> {
        let j = jump(stub + s.len(), back)?;
        s.extend(j);
        Some(())
    };
    match f.kind {
        Kind::MovReg | Kind::MovImm => {
            s.push(0x9c); // pushfq
            let imm = &code[f.imm..f.imm + f.imm_len];
            match code[f.op] {
                0x88 => same_operand(&mut s, 0x38, None, &[]),
                0x89 => same_operand(&mut s, 0x39, None, &[]),
                0xc6 => same_operand(&mut s, 0x80, Some(7), imm),
                _ => same_operand(&mut s, 0x81, Some(7), imm),
            }
            // je skip: over popfq, the original and its jump back.
            s.extend([0x74, u8::try_from(1 + original.len() + 5).ok()?]);
            s.push(0x9d); // popfq
            s.extend_from_slice(original);
            back_from(&mut s)?;
            s.push(0x9d); // skip: popfq
            back_from(&mut s)?;
        }
        Kind::OrBit => {
            let bit = code[f.imm];
            same_operand(&mut s, 0xf6, Some(0), &[bit]); // test r/m8, bit
            let mut set = Vec::new();
            same_operand(&mut set, 0xf6, Some(0), &[0xff]); // test r/m8, FFh: the or's flags
            // jz do: over the second test and its jump back.
            s.extend([0x74, u8::try_from(set.len() + 5).ok()?]);
            s.extend(set);
            back_from(&mut s)?;
            s.extend_from_slice(original); // do: the or
            back_from(&mut s)?;
        }
    }
    Some(s)
}

/// Memory for stubs within a `jmp rel32` of `at`.
const STUBS_LEN: usize = 64 << 10;

fn near(at: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
    };
    let at = at & !0xffff;
    (1..0x700)
        .flat_map(|k: usize| [at.checked_sub(k << 20), at.checked_add(k << 20)])
        .flatten()
        .find_map(|place| {
            // SAFETY: reserves free memory at that address, or fails.
            let got = unsafe {
                VirtualAlloc(
                    place as *const _,
                    STUBS_LEN,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            } as usize;
            (got != 0).then_some(got)
        })
}

/// Stub memory made so far: (start, bytes used). A fault inside one is not a title place.
static STUB_AREAS: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());
/// The first stub area's start and end, for the fault handler's look (atomics).
static AREAS_AT: [[AtomicUsize; 2]; 8] = [const { [const { AtomicUsize::new(0) }; 2] }; 8];

fn in_stubs(rip: usize) -> bool {
    AREAS_AT.iter().any(|a| {
        let (from, to) = (a[0].load(Relaxed), a[1].load(Relaxed));
        from <= rip && rip < to
    })
}

/// Room for `len` bytes of stub within reach of `site`.
fn room(site: usize, len: usize) -> Option<usize> {
    let mut areas = STUB_AREAS.lock().unwrap_or_else(|e| e.into_inner());
    let fits = |&(start, used): &(usize, usize)| {
        used + len <= STUBS_LEN
            && jump(site, start + used).is_some()
            && jump(start + used + len, site).is_some()
    };
    let i = match areas.iter().position(fits) {
        Some(i) => i,
        None => {
            if areas.len() >= AREAS_AT.len() {
                return None;
            }
            let start = near(site)?;
            AREAS_AT[areas.len()][0].store(start, Relaxed);
            AREAS_AT[areas.len()][1].store(start + STUBS_LEN, Relaxed);
            areas.push((start, 0));
            areas.len() - 1
        }
    };
    let (start, used) = areas[i];
    areas[i].1 = (used + len).next_multiple_of(16);
    Some(start + used)
}

/// One thread at a time changes code.
static PATCHING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Places whose first 5 bytes cross 16 aligned ones, while they are changed, and where a thread
/// that meets the `int3` put there goes: `[place, stub]` (kept: a place is only ever sent to its
/// own stub, which does what its instruction does).
static TRAPS: [[AtomicUsize; 2]; 64] = [const { [const { AtomicUsize::new(0) }; 2] }; 64];

/// Where a breakpoint at `at` goes, if it is one [`swap5`] put there.
pub(crate) fn trapped(at: usize) -> Option<usize> {
    TRAPS
        .iter()
        .find(|t| t[0].load(Relaxed) == at)
        .map(|t| t[1].load(Relaxed))
        .filter(|&to| to != 0)
}

/// Replaces the 5 bytes at `at`, which are `was`, by `new`: whether they are `new` now. Inside 16
/// aligned bytes, in one store other threads see whole. Across them, in three: an `int3` over the
/// first byte (one store; a thread that meets it is sent to `trap`, the stub, by the fault
/// handler: [`trapped`]), the other four (no thread runs them while the `int3` stands: a thread
/// is only ever at an instruction's start), then the first byte.
///
/// # Safety
/// `at` is in code that stays mapped, `new` does there what `was` does, and `trap` does what the
/// instruction at `at` does and goes on behind it.
pub(crate) unsafe fn swap5(at: usize, was: [u8; 5], new: [u8; 5], trap: usize) -> bool {
    if (at & 15) + 5 <= 16 {
        // SAFETY: by the caller.
        return unsafe { swap(at, &was, &new) };
    }
    let _one = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: by the caller: 5 bytes of mapped code.
    let now: [u8; 5] = unsafe { (at as *const [u8; 5]).read_volatile() };
    if now == new {
        return true;
    }
    if now != was {
        return false;
    }
    let Some(slot) = TRAPS.iter().find(|t| t[0].load(Relaxed) == at).or_else(|| {
        TRAPS
            .iter()
            .find(|t| t[0].compare_exchange(0, at, Relaxed, Relaxed).is_ok())
    }) else {
        return false;
    };
    slot[1].store(trap, Relaxed);
    // SAFETY: by the caller; the steps as in the doc above.
    unsafe {
        if !swap_locked(at, &was[..1], &[0xcc]) {
            return false;
        }
        if !put(at + 1, &new[1..]) {
            swap_locked(at, &[0xcc], &was[..1]);
            return false;
        }
        swap_locked(at, &[0xcc], &new[..1])
    }
}

/// Writes `bytes` into code at `at` (no thread runs them meanwhile).
///
/// # Safety
/// As [`swap5`]'s.
unsafe fn put(at: usize, bytes: &[u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut old = 0u32;
    // SAFETY: mapped code, made writable for the write and put back.
    unsafe {
        if VirtualProtect(
            at as *const _,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        VirtualProtect(at as *const _, bytes.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, bytes.len());
    }
    true
}

/// [`swap5`] inside 16 aligned bytes, for any length.
///
/// # Safety
/// As [`swap5`]'s.
unsafe fn swap(at: usize, was: &[u8], new: &[u8]) -> bool {
    let _one = PATCHING.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: by the caller.
    unsafe { swap_locked(at, was, new) }
}

/// [`swap`] with [`PATCHING`] held.
///
/// # Safety
/// As [`swap5`]'s.
unsafe fn swap_locked(at: usize, was: &[u8], new: &[u8]) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let (offset, n) = (at & 15, new.len());
    if offset + n > 16 || was.len() != n || !std::is_x86_feature_detected!("cmpxchg16b") {
        return false;
    }
    let word = (at & !15) as *mut u128;
    let mut old = 0u32;
    // SAFETY: the aligned 16 bytes around `at` lie in one page of mapped code, made writable for
    // the store and put back; the processor has the instruction (asked above).
    unsafe {
        if VirtualProtect(word.cast(), 16, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        let mut now = std::arch::x86_64::cmpxchg16b(word, 0, 0, SeqCst, SeqCst);
        let done = loop {
            let mut bytes = now.to_le_bytes();
            if bytes[offset..offset + n] == *new {
                break true;
            }
            if bytes[offset..offset + n] != *was {
                break false;
            }
            bytes[offset..offset + n].copy_from_slice(new);
            let there = std::arch::x86_64::cmpxchg16b(
                word,
                now,
                u128::from_le_bytes(bytes),
                SeqCst,
                SeqCst,
            );
            if there == now {
                break true;
            }
            now = there;
        };
        VirtualProtect(word.cast(), 16, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), word.cast(), 16);
        done
    }
}

/// A patched place: its address, its first 5 bytes, the jump that replaces them, the
/// instruction's bytes, whether the jump is in now, whether it was logged.
struct Patched {
    at: usize,
    was: [u8; 5],
    jump: [u8; 5],
    code: Vec<u8>,
    stub: Vec<u8>,
    stub_at: usize,
    on: bool,
    told: bool,
}
static PATCHED: std::sync::Mutex<Vec<Patched>> = std::sync::Mutex::new(Vec::new());

/// Places by a hash of their address: `[address, faults leaving the bytes, faults changing
/// them, state (0 counting, 1 patched, 2 refused)]`.
const PLACES: usize = 1 << 11;
static PLACE: [[AtomicU64; 4]; PLACES] = [const { [const { AtomicU64::new(0) }; 4] }; PLACES];

fn place(rip: usize) -> Option<&'static [AtomicU64; 4]> {
    let s =
        &PLACE[((rip as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 53) as usize & (PLACES - 1)];
    let there = s[0]
        .compare_exchange(0, rip as u64, Relaxed, Relaxed)
        .unwrap_or_else(|t| t);
    (there == 0 || there == rip as u64).then_some(s)
}

/// Opening faults by the store's kind (`crate::copywhy::F_*`), since the last line, while armed.
static KINDS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

fn refuse(slot: &[AtomicU64; 4], why: Refuse) {
    if slot[3].compare_exchange(0, 2, Relaxed, Relaxed).is_ok() {
        REFUSED[why as usize].fetch_add(1, Relaxed);
    }
}

/// Whether `rip` is in an image of the title's (`victory-image-*.dll`).
fn titles(rip: usize) -> bool {
    crate::titlewrite::place(rip).is_some_and(|(image, _)| image.starts_with("victory-image-"))
}

/// A write of the title's at `at` faulted on a guarded block (not one of ours); the faulting
/// store is counted for its place, and the place patched when it qualifies. `true`: patched
/// now, the context runs the patched code from its own address (nothing else to do).
pub(crate) fn fault(
    context: &windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    at: usize,
) -> bool {
    if !READY.load(Relaxed) {
        return false;
    }
    let kind = crate::titlewrite::fault_class(context, at);
    KINDS[kind.min(4)].fetch_add(1, Relaxed);
    let rip = context.Rip as usize;
    if !matches!(kind, crate::copywhy::F_SAME | crate::copywhy::F_CHANGES) || in_stubs(rip) {
        return false;
    }
    let Some(slot) = place(rip) else {
        return false;
    };
    if slot[3].load(Relaxed) != 0 {
        return false;
    }
    let same = if kind == crate::copywhy::F_SAME {
        slot[1].fetch_add(1, Relaxed) + 1
    } else {
        slot[1].load(Relaxed)
    };
    let changed = if kind == crate::copywhy::F_CHANGES {
        slot[2].fetch_add(1, Relaxed) + 1
    } else {
        slot[2].load(Relaxed)
    };
    if same < AFTER_NOW.load(Relaxed) || kind != crate::copywhy::F_SAME || pair().get() != Some("1")
    {
        return false;
    }
    if changed * 10 > same {
        refuse(slot, Refuse::Mixed);
        return false;
    }
    match make(rip) {
        Ok(()) => {
            slot[3].store(1, Relaxed);
            true
        }
        Err(why) => {
            refuse(slot, why);
            false
        }
    }
}

/// Patches the store at `rip`.
fn make(rip: usize) -> Result<(), Refuse> {
    let mut code = [0u8; 15];
    if !crate::host::read_into(rip as *const u8, &mut code) {
        return Err(Refuse::Unreadable);
    }
    let f = parse(&code)?;
    if !titles(rip) {
        return Err(Refuse::NotTitle);
    }
    // (The stub's length does not depend on where it is.)
    let len = stub(&code, &f, rip, rip).ok_or(Refuse::NoRoom)?.len();
    let at = room(rip, len).ok_or(Refuse::NoRoom)?;
    let body = stub(&code, &f, rip, at).ok_or(Refuse::NoRoom)?;
    let jump = jump(rip, at).ok_or(Refuse::NoRoom)?;
    let was: [u8; 5] = code[..5].try_into().map_err(|_| Refuse::Form)?;
    // SAFETY: memory of ours that nothing runs yet; then the title's code, where this store just
    // faulted (mapped while its image is), whose jump does what the store does (module doc).
    unsafe {
        std::ptr::copy_nonoverlapping(body.as_ptr(), at as *mut u8, body.len());
        windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            at as *const _,
            body.len(),
        );
        if !swap5(rip, was, jump, at) {
            return Err(Refuse::Failed);
        }
    }
    PATCHED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Patched {
            at: rip,
            was,
            jump,
            code: code[..f.len].to_vec(),
            stub: body,
            stub_at: at,
            on: true,
            told: false,
        });
    Ok(())
}

/// Patched places since the start.
static MADE: AtomicU64 = AtomicU64::new(0);

/// Once a second: reads the pair (so the fault handler may), puts the patches in or out as the
/// arm in force says, logs new ones, and appends its counts to `parts` (the `same stores` line).
pub(crate) fn line(frames: f64) -> Option<String> {
    let either = pair().either(|v| v == "1");
    AFTER_NOW.store(after(), Relaxed);
    READY.store(either, Relaxed);
    if !either {
        return None;
    }
    let on = pair().get() == Some("1");
    let mut patched = PATCHED.lock().unwrap_or_else(|e| e.into_inner());
    for p in patched.iter_mut() {
        if p.on != on {
            let (from, to) = if on { (p.was, p.jump) } else { (p.jump, p.was) };
            // SAFETY: as in `make`: the jump and the bytes it replaced do the same.
            if unsafe { swap5(p.at, from, to, p.stub_at) } {
                p.on = on;
            }
        }
        if !p.told {
            p.told = true;
            MADE.fetch_add(1, Relaxed);
            let (image, offset) = crate::titlewrite::place(p.at).unwrap_or_default();
            let hex = |b: &[u8]| {
                b.iter()
                    .map(|x| format!("{x:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            tracing::info!(
                "same site patched (VICTORY_SAME_SITE): {image}+{offset:x}: {} -> {} (jump to a stub: {})",
                hex(&p.code),
                hex(&p.jump),
                hex(&p.stub)
            );
        }
    }
    let applied = patched.iter().filter(|p| p.on).count();
    drop(patched);
    let kinds = KINDS.each_ref().map(|a| a.swap(0, Relaxed));
    let per = |n: u64| n as f64 / frames;
    let refused: Vec<String> = REFUSALS
        .iter()
        .zip(&REFUSED)
        .skip(1)
        .map(|(name, n)| (name, n.load(Relaxed)))
        .filter(|(_, n)| *n != 0)
        .map(|(name, n)| format!("{name} {n}"))
        .collect();
    Some(format!(
        "; same sites (VICTORY_SAME_SITE={} now, after {} faults): places patched {} (jumps in now {}), refused since the start: {}; \
         opening faults a frame by store: leaving the bytes {:.1}, changing them {:.1}, locked or exchange {:.1}, not decoded {:.1}",
        if on { 1 } else { 0 },
        after(),
        MADE.load(Relaxed),
        applied,
        if refused.is_empty() {
            "none".to_owned()
        } else {
            refused.join(", ")
        },
        per(kinds[1]),
        per(kinds[2]),
        per(kinds[3]),
        per(kinds[4]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stores_are_read_and_refused_by_why() {
        // or byte [r9+9eh], 1 (the title's busiest, 8 bytes)
        let f = parse(&[0x41, 0x80, 0x89, 0x9e, 0, 0, 0, 1]).unwrap();
        assert_eq!(
            (f.kind, f.op, f.modrm, f.imm, f.len),
            (Kind::OrBit, 1, 2, 7, 8)
        );
        // or byte [r9+31h], 80h (5 bytes)
        assert_eq!(parse(&[0x41, 0x80, 0x49, 0x31, 0x80]).map(|f| f.len), Ok(5));
        // mov qword [r14], 0 (7 bytes)
        let f = parse(&[0x49, 0xc7, 0x06, 0, 0, 0, 0]).unwrap();
        assert_eq!((f.kind, f.imm, f.imm_len, f.len), (Kind::MovImm, 3, 4, 7));
        // mov word [rcx+10h], 1234h
        assert_eq!(
            parse(&[0x66, 0xc7, 0x41, 0x10, 0x34, 0x12]).map(|f| (f.imm_len, f.len)),
            Ok((2, 6))
        );
        // mov [rcx+rax+48h], rbx
        assert_eq!(
            parse(&[0x48, 0x89, 0x5c, 0x01, 0x48]).map(|f| (f.kind, f.len)),
            Ok((Kind::MovReg, 5))
        );
        // mov [rbx], rdx: 3 bytes
        assert_eq!(parse(&[0x48, 0x89, 0x13]), Err(Refuse::Short));
        // mov [rip+x], eax
        assert_eq!(parse(&[0x89, 0x05, 1, 2, 3, 4]), Err(Refuse::RipRelative));
        // mov [rsp+8], rax; but [r12+8] is fine
        assert_eq!(parse(&[0x48, 0x89, 0x44, 0x24, 0x08]), Err(Refuse::RspBase));
        assert_eq!(parse(&[0x49, 0x89, 0x44, 0x24, 0x08]).map(|f| f.len), Ok(5));
        // or byte [rsp+8], 4: no push in its stub
        assert_eq!(parse(&[0x80, 0x4c, 0x24, 0x08, 0x04]).map(|f| f.len), Ok(5));
        // lock or; rep stos; or of two bits; add
        assert_eq!(parse(&[0xf0, 0x80, 0x49, 0x31, 0x80]), Err(Refuse::Locked));
        assert_eq!(parse(&[0xf3, 0x48, 0xab]), Err(Refuse::Repeat));
        assert_eq!(parse(&[0x41, 0x80, 0x49, 0x31, 0x81]), Err(Refuse::Bits));
        assert_eq!(parse(&[0x48, 0x01, 0x44, 0x01, 0x48]), Err(Refuse::Form));
        // mov to a register
        assert_eq!(parse(&[0x48, 0x89, 0xd8, 0x90, 0x90]), Err(Refuse::Form));
    }

    /// Code made in memory of its own, runnable.
    struct Exec(usize);

    impl Exec {
        fn new(len: usize) -> Exec {
            use windows_sys::Win32::System::Memory::{
                MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
            };
            // SAFETY: fresh memory.
            let at = unsafe {
                VirtualAlloc(
                    std::ptr::null(),
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            } as usize;
            assert_ne!(at, 0);
            Exec(at)
        }
    }

    impl Drop for Exec {
        fn drop(&mut self) {
            // SAFETY: ours.
            unsafe {
                windows_sys::Win32::System::Memory::VirtualFree(
                    self.0 as *mut _,
                    0,
                    windows_sys::Win32::System::Memory::MEM_RELEASE,
                )
            };
        }
    }

    /// Runs `insn` with rbx, rdx, r9, r14 = `regs` and the flags `xor eax, eax; stc` leave
    /// (ZF PF CF set), patched to its stub or not: (flags after, rbx, rdx, r9, r14 after).
    fn run(insn: &[u8], regs: [u64; 4], patched: bool, offset: usize) -> (u64, [u64; 4]) {
        let harness = Exec::new(4096);
        let mut out = Box::new([0u64; 4]);
        let out_at = out.as_mut_ptr();
        let mut c: Vec<u8> = vec![0x53, 0x41, 0x56]; // push rbx; push r14
        for (prefix, op, v) in [
            (0x48u8, 0xbbu8, regs[0]),
            (0x48, 0xba, regs[1]),
            (0x49, 0xb9, regs[2]),
            (0x49, 0xbe, regs[3]),
        ] {
            c.extend([prefix, op]);
            c.extend(v.to_le_bytes());
        }
        c.extend([0x31, 0xc0, 0xf9]); // xor eax, eax; stc
        while (harness.0 + c.len()) % 16 != offset {
            c.push(0x90);
        }
        let site = harness.0 + c.len();
        c.extend_from_slice(insn);
        c.extend([0x9c, 0x58]); // pushfq; pop rax
        c.extend([0x49, 0xbb]); // mov r11, out
        c.extend((out_at as u64).to_le_bytes());
        c.extend([
            0x49, 0x89, 0x1b, 0x49, 0x89, 0x53, 0x08, 0x4d, 0x89, 0x4b, 0x10, 0x4d, 0x89, 0x73,
            0x18,
        ]); // mov [r11..], rbx rdx r9 r14
        c.extend([0x41, 0x5e, 0x5b, 0xc3]); // pop r14; pop rbx; ret
        // SAFETY: our own executable memory.
        unsafe { std::ptr::copy_nonoverlapping(c.as_ptr(), harness.0 as *mut u8, c.len()) };
        let stubs = Exec::new(4096);
        if patched {
            let f = parse(insn).unwrap();
            let body = stub(insn, &f, site, stubs.0).unwrap();
            // SAFETY: ours.
            unsafe {
                std::ptr::copy_nonoverlapping(body.as_ptr(), stubs.0 as *mut u8, body.len());
                assert!(swap5(
                    site,
                    insn[..5].try_into().unwrap(),
                    jump(site, stubs.0).unwrap(),
                    stubs.0
                ));
            }
            // Across 16 bytes: a thread meeting the int3 meanwhile would be sent to the stub.
            if offset + 5 > 16 {
                assert_eq!(trapped(site), Some(stubs.0));
            }
        }
        // SAFETY: the code above: saves what it changes of the callee-saved registers, returns.
        let f: extern "C" fn() -> u64 = unsafe { std::mem::transmute(harness.0) };
        let flags = f();
        if patched {
            // Out again, as for arm 0: the title's bytes as they were.
            let was: [u8; 5] = insn[..5].try_into().unwrap();
            // SAFETY: ours.
            unsafe {
                assert!(swap5(site, jump(site, stubs.0).unwrap(), was, stubs.0));
                assert_eq!(
                    std::slice::from_raw_parts(site as *const u8, insn.len()),
                    insn
                );
            }
        }
        // SAFETY: written by the code above.
        (flags, unsafe { out_at.cast::<[u64; 4]>().read_volatile() })
    }

    /// Writes to `target` seen by the kernel's write watch while `f` runs.
    fn watched(target: usize, f: impl FnOnce()) -> usize {
        use windows_sys::Win32::System::Memory::{GetWriteWatch, ResetWriteWatch};
        // SAFETY: our own write-watched memory.
        unsafe { ResetWriteWatch(target as *mut _, 4096) };
        f();
        let (mut found, mut count, mut gran) = ([0usize; 4], 4usize, 0u32);
        // SAFETY: as above, room for the answers.
        unsafe {
            GetWriteWatch(
                0,
                target as *mut _,
                4096,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut gran,
            )
        };
        count
    }

    fn page() -> usize {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        };
        // SAFETY: fresh memory, write-watched.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE | 0x20_0000,
                PAGE_READWRITE,
            )
        } as usize;
        assert_ne!(at, 0);
        at
    }

    #[test]
    fn stubs_store_only_what_differs_and_keep_flags_and_registers() {
        const AF: u64 = 1 << 4;
        let target = page();
        let cell = |off: usize| (target + off) as *mut u64;
        // (instruction, registers, the offset it writes, the value there equal, the value after a store)
        // mov qword [r14], 0
        let mov_imm = [0x49u8, 0xc7, 0x06, 0, 0, 0, 0];
        // mov [r9+10h], rdx (with a 32-bit displacement: 7 bytes)
        let mov_reg = [0x49u8, 0x89, 0x91, 0x10, 0, 0, 0];
        // mov word [r9+20h], 1234h
        let mov_word = [0x66u8, 0x41, 0xc7, 0x41, 0x20, 0x34, 0x12];
        // mov byte [rbx+30h], 5Ah (with a 32-bit displacement: 7 bytes)
        let mov_byte = [0xc6u8, 0x83, 0x30, 0, 0, 0, 0x5a];
        // or byte [r9+9eh], 1
        let or_bit = [0x41u8, 0x80, 0x89, 0x9e, 0, 0, 0, 1];
        let regs = [
            target as u64,
            0x1122_3344_5566_7788,
            target as u64,
            target as u64,
        ];
        let cases: [(&[u8], usize, u64, u64); 5] = [
            (&mov_imm, 0, 0, 0),
            (&mov_reg, 0x10, 0x1122_3344_5566_7788, 0x1122_3344_5566_7788),
            (&mov_word, 0x20, 0x1234, 0x1234),
            (&mov_byte, 0x30, 0x5a, 0x5a),
            (&or_bit, 0x98, 1 << 48, 1 << 48),
        ];
        for ((insn, off, equal, stored), offset) in cases
            .into_iter()
            .flat_map(|c| [0, 11, 14, 15].map(|o| (c, o)))
        {
            // The original: the flags and registers it leaves.
            // SAFETY (all cells): inside `target`'s page.
            unsafe { cell(off).write(equal) };
            let (want_flags, want_regs) = run(insn, regs, false, offset);
            // Patched, equal: no write.
            unsafe { cell(off).write(equal) };
            let mut got = (0, [0; 4]);
            assert_eq!(
                watched(target, || got = run(insn, regs, true, offset)),
                0,
                "{insn:02x?}: equal bytes are not written"
            );
            assert_eq!(
                (got.0 & !AF, got.1),
                (want_flags & !AF, want_regs),
                "{insn:02x?}: flags and registers"
            );
            assert_eq!(unsafe { cell(off).read() }, equal);
            // Patched, different: written, as by the original.
            let other = equal ^ if off == 0x98 { 1 << 48 } else { 0x3c };
            unsafe { cell(off).write(other) };
            let (want_flags, _) = run(insn, regs, false, offset);
            let after = unsafe { cell(off).read() };
            unsafe { cell(off).write(other) };
            assert_eq!(
                watched(target, || got = run(insn, regs, true, offset)),
                1,
                "{insn:02x?}: different bytes are written"
            );
            assert_eq!(unsafe { cell(off).read() }, after);
            assert_eq!(after & stored, stored);
            assert_eq!((got.0 & !AF, got.1), (want_flags & !AF, want_regs));
        }
    }
}
