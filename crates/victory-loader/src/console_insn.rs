//! Console CPU instructions this CPU lacks, carried out on the faulting thread's saved state.
//!
//! The title is built for the console's Zen 2 processor and runs natively. Where the host lacks
//! one of the instructions it uses (AMD's `clzero`, `monitorx`, `mwaitx`, `rdpru` and SSE4a's
//! `extrq`/`insertq` on every Intel processor; `clwb` and `rdpid` on older ones), the processor
//! raises an illegal-instruction exception, and the vectored handler in `crash` hands the saved
//! context to [`emulate`], which does the instruction's work on it and steps over it.
//!
//! Written for this repository from the processor vendors' public manuals, under the
//! repository's licence: the AMD64 Architecture Programmer's Manual, volume 3 (publication
//! 24594: instruction encoding, and CLWB, CLZERO, MONITORX, MWAITX, RDPRU, RDPID, ADD, CMP, Jcc,
//! MOV) and volume 4 (publication 26568: EXTRQ, INSERTQ), and the Intel 64 and IA-32
//! Architectures Software Developer's Manual, volume 2 (RDPID, CLWB).
//!
//! Two loop shapes around `clzero` and `clwb` that `crash`'s older fallback already finishes
//! whole in one exception are left to it (see [`second_clzero_loop`], [`write_back_loop`]).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, M128A};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
    VirtualQuery,
};

use crate::crash::{CMP_FLAGS, cmp_flags};
use crate::site_patch::{self, Wait};

/// `EXCEPTION_CONTINUE_EXECUTION`.
const CONTINUE: i32 = -1;
/// Left to the next handler, nothing changed.
const NOT_MINE: i32 = 0;
/// The longest instruction the architecture allows.
const MAX_LEN: usize = 15;
/// Cache line, as `clzero` zeroes it (64 on Zen 2 and every host this runs on).
const LINE: u64 = 64;
/// The most one exception zeroes for a `clzero` loop; the rest at the next fault.
const LOOP_CAP: u64 = 1 << 31;
const PAGE: usize = 0x1000;

// ---------------------------------------------------------------------------------------------
// Decoding (APM vol. 3 chapter 1: legacy prefixes, REX, ModRM, SIB, displacement).

/// The instructions this module carries out, as decoded at the faulting address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    /// `clzero`; `eax` when an address-size prefix makes the address 32 bits.
    Clzero {
        eax: bool,
    },
    Monitorx,
    Mwaitx,
    Rdpru,
    /// `rdpid` into this general register.
    Rdpid(u8),
    /// `clwb` with a memory operand (never read).
    Clwb,
    /// `extrq`: the register worked on, and where length and index come from.
    Extrq {
        xmm: u8,
        field: Field,
    },
    /// `insertq`: into `dst`'s low quadword from `src`'s.
    Insertq {
        dst: u8,
        src: u8,
        field: Field,
    },
}

/// Length and index of an SSE4a bit field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    /// From the two immediate bytes (length, index).
    Given(u8, u8),
    /// From this XMM register: bits 5:0 and 13:8 of its low quadword for `extrq`, of its high
    /// quadword for `insertq`.
    In(u8),
}

/// The prefixes in front of an opcode.
#[derive(Default)]
struct Prefixes {
    /// 66
    operand: bool,
    /// 67
    address: bool,
    /// 64 or 65: segments whose base still applies in 64-bit mode.
    fs_gs: bool,
    /// F2
    repne: bool,
    /// F3
    rep: bool,
    /// The REX byte right before the opcode, 0 for none.
    rex: u8,
}

impl Prefixes {
    /// REX.R as the fourth bit of ModRM.reg.
    fn r(&self) -> u8 {
        (self.rex & 4) << 1
    }

    /// REX.B as the fourth bit of ModRM.rm.
    fn b(&self) -> u8 {
        (self.rex & 1) << 3
    }
}

/// The instruction at the start of `code` (only the bytes known readable) and its length, if
/// it is one of this module's; `None` for anything else (UD2 among them) and for a form whose
/// bytes run past `code`.
fn decode(code: &[u8]) -> Option<(Op, usize)> {
    let code = &code[..code.len().min(MAX_LEN)];
    let mut p = Prefixes::default();
    let mut at = 0;
    let opcode = loop {
        let byte = *code.get(at)?;
        match byte {
            // CS, ES, SS, DS: ignored in 64-bit mode.
            0x26 | 0x2e | 0x36 | 0x3e => {}
            0x64 | 0x65 => p.fs_gs = true,
            0x66 => p.operand = true,
            0x67 => p.address = true,
            0xf2 => p.repne = true,
            0xf3 => p.rep = true,
            // LOCK makes every instruction here #UD on the console too.
            0xf0 => return None,
            0x40..=0x4f => {
                p.rex = byte;
                at += 1;
                continue;
            }
            _ => break byte,
        }
        // A REX prefix counts only right before the opcode; a legacy prefix after it voids it.
        p.rex = 0;
        at += 1;
    };
    if opcode != 0x0f {
        return None;
    }
    let second = *code.get(at + 1)?;
    let modrm_at = at + 2;
    let modrm = *code.get(modrm_at)?;
    let (mode, reg, rm) = (modrm >> 6, (modrm >> 3) & 7, modrm & 7);
    let (op, len) = match second {
        // 0F 01 with fixed ModRM bytes. Not established from the manuals for 66/F2/F3 or REX
        // in front of these (other instructions of the group are told apart by such
        // prefixes), so those are left alone; FS/GS on `clzero` would add a segment base.
        0x01 => {
            if p.operand || p.rep || p.repne || p.rex != 0 {
                return None;
            }
            let op = match modrm {
                0xfa => Op::Monitorx,
                0xfb => Op::Mwaitx,
                0xfc if !p.fs_gs => Op::Clzero { eax: p.address },
                0xfd => Op::Rdpru,
                _ => return None,
            };
            (op, modrm_at + 1)
        }
        // 66 0F AE /6, memory operand: `clwb`. Without 66 it is `xsaveopt`, /7 `clflushopt`,
        // mod 3 other instructions; with F2/F3 not established.
        0xae => {
            if !p.operand || p.rep || p.repne || mode == 3 || reg != 6 {
                return None;
            }
            (Op::Clwb, modrm_at + memory_operand_len(code, modrm_at)?)
        }
        // F3 0F C7 /7, register operand: `rdpid` (without F3, `rdseed`).
        0xc7 => {
            if !p.rep || p.repne || p.operand || mode != 3 || reg != 7 {
                return None;
            }
            (Op::Rdpid(rm | p.b()), modrm_at + 1)
        }
        // 66 (extrq) or F2 (insertq) 0F 78 / 0F 79, register forms. Exactly one of the two
        // mandatory prefixes and no F3; without them 0F 78/79 are `vmread`/`vmwrite`.
        0x78 | 0x79 => {
            if mode != 3 || p.rep || p.operand == p.repne {
                return None;
            }
            let (reg, rm) = (reg | p.r(), rm | p.b());
            let immediates = second == 0x78;
            let (field, len) = if immediates {
                let length = *code.get(modrm_at + 1)?;
                let index = *code.get(modrm_at + 2)?;
                (Field::Given(length, index), modrm_at + 3)
            } else {
                (Field::In(rm), modrm_at + 1)
            };
            let op = match (p.operand, immediates) {
                // 66 0F 78 /0 ib ib: the register is ModRM.rm.
                (true, true) if modrm & 0x38 == 0 => Op::Extrq { xmm: rm, field },
                (true, true) => return None,
                (true, false) => Op::Extrq { xmm: reg, field },
                (false, _) => Op::Insertq {
                    dst: reg,
                    src: rm,
                    field,
                },
            };
            (op, len)
        }
        _ => return None,
    };
    (len <= code.len()).then_some((op, len))
}

/// Bytes of a memory operand from its ModRM byte at `at` on: ModRM, SIB, displacement. The
/// same with a 67 prefix (32-bit addressing has the same layout in 64-bit mode); REX.B does not
/// change which forms have a displacement.
fn memory_operand_len(code: &[u8], at: usize) -> Option<usize> {
    let modrm = *code.get(at)?;
    let (mode, rm) = (modrm >> 6, modrm & 7);
    let mut len = 1;
    // mod 00 rm 101: RIP-relative, disp32.
    let mut disp32_alone = mode == 0 && rm == 5;
    if rm == 4 {
        // mod 00 with SIB base 101: no base, disp32.
        disp32_alone = mode == 0 && *code.get(at + 1)? & 7 == 5;
        len += 1;
    }
    Some(
        len + match mode {
            1 => 1,
            2 => 4,
            _ if disp32_alone => 4,
            _ => 0,
        },
    )
}

/// The register `cmp rax, reg` compares with if `code` is the 12-byte loop
/// `clzero; add rax, 0x40; cmp rax, reg; jb back` (`0F 01 FC`, `48 83 C0 40`,
/// `REX.W 39 /r` with ModRM.rm = rax, `72 F4`), `reg` not rax.
fn first_clzero_loop(code: &[u8]) -> Option<u8> {
    let &[
        0x0f,
        0x01,
        0xfc,
        0x48,
        0x83,
        0xc0,
        0x40,
        rex @ (0x48 | 0x4c),
        0x39,
        modrm,
        0x72,
        0xf4,
        ..,
    ] = code
    else {
        return None;
    };
    let reg = ((modrm >> 3) & 7) | ((rex & 4) << 1);
    (modrm & 0xc7 == 0xc0 && reg != 0).then_some(reg)
}

/// Whether the unprefixed `clzero` at `rip` (its bytes and what follows in `code`) is the one
/// inside `mov rax, a; add a, 0x40; clzero; cmp a, b; jb back` with all 15 bytes in `rip`'s
/// page: `crash`'s fallback zeroes that whole loop in one exception, which is cheaper than a
/// line per exception here.
fn second_clzero_loop(rip: usize, code: &[u8]) -> bool {
    if !(7..=PAGE - 8).contains(&(rip & (PAGE - 1))) {
        return false;
    }
    let &[_, _, _, cmp_rex @ 0x48..=0x4f, 0x39, cmp, 0x72, 0xf1, ..] = code else {
        return false;
    };
    // SAFETY: the seven bytes before `rip` lie in `rip`'s page, which is readable (the
    // caller read `code` from it).
    let before = unsafe { ((rip - 7) as *const [u8; 7]).read() };
    // mov r/m64 (rax), a: REX.W [R] 89 /r; add a, 0x40: REX.W [B] 83 /0 ib.
    let [
        mov_rex @ (0x48 | 0x4c),
        0x89,
        mov,
        add_rex @ (0x48 | 0x49),
        0x83,
        add,
        0x40,
    ] = before
    else {
        return false;
    };
    let a = ((mov >> 3) & 7) | ((mov_rex & 4) << 1);
    let b = ((cmp >> 3) & 7) | ((cmp_rex & 4) << 1);
    mov & 0xc7 == 0xc0
        && add & 0xf8 == 0xc0
        && ((add & 7) | ((add_rex & 1) << 3)) == a
        && cmp >> 6 == 3
        && ((cmp & 7) | ((cmp_rex & 1) << 3)) == a
        && a != 0
        && b != 0
}

/// Whether the `clwb` at `rip` heads the write-back loop
/// `clwb [base]; add base, 0x40; cmp base, limit; jbe back`, all of it in `rip`'s page:
/// `crash`'s fallback finishes that one whole in one exception.
fn write_back_loop(rip: usize, code: &[u8]) -> bool {
    let (rex, at) = match code {
        [0x66, rex @ (0x40 | 0x41), ..] => (*rex, 2),
        [0x66, ..] => (0, 1),
        _ => return false,
    };
    let Some(
        &[
            0x0f,
            0xae,
            m,
            add_rex,
            0x83,
            add,
            0x40,
            cmp_rex @ 0x48..=0x4f,
            0x39,
            cmp,
            0x76,
            back,
        ],
    ) = code.get(at..at + 12)
    else {
        return false;
    };
    let len = at + 12;
    let base = (m & 7) | ((rex & 1) << 3);
    let limit = ((cmp >> 3) & 7) | ((cmp_rex & 4) << 1);
    // clwb [base] without SIB or displacement.
    m >> 6 == 0
        && (m >> 3) & 7 == 6
        && !matches!(m & 7, 4 | 5)
        && add_rex == (0x48 | (base >> 3))
        && add == (0xc0 | (base & 7))
        && cmp >> 6 == 3
        && ((cmp & 7) | ((cmp_rex & 1) << 3)) == base
        && limit != base
        && i64::from(back as i8) == -(len as i64)
        && (rip & (PAGE - 1)) + len <= PAGE
}

/// Whether `code`, at an address that just raised #UD, now holds what an in-place replacement
/// puts there (a 3-byte no-op, `pause` and a no-op, or a jump to plain stores): another
/// thread replaced the instruction after this one fetched it. None of these can raise #UD.
fn replaced_meanwhile(code: &[u8]) -> bool {
    code.starts_with(&site_patch::wait_patch(Wait::Monitorx))
        || code.starts_with(&site_patch::wait_patch(Wait::Mwaitx))
        || (code.len() >= 5 && code[0] == 0xe9)
}

// ---------------------------------------------------------------------------------------------
// Memory: what Windows says, remembered.

/// Windows' answers about memory, remembered without locks. Each slot is one window of pages
/// that answered yes, packed in one word with how many more uses it has before Windows is asked
/// again: a window freed or reprotected since is seen afresh within [`USES`] uses.
struct Remembered<const N: usize> {
    slots: [AtomicU64; N],
    next: AtomicUsize,
}

// A slot: first page (35 bits: user addresses lie below 2^47), pages (17), uses left (12).
const USE_BITS: u32 = 12;
const PAGE_BITS: u32 = 17;
const USES: u64 = (1 << USE_BITS) - 1;
const MAX_PAGES: u64 = (1 << PAGE_BITS) - 1;
const FIRST_PAGES: u64 = 1 << 35;

impl<const N: usize> Remembered<N> {
    const fn new() -> Self {
        Self {
            slots: [const { AtomicU64::new(0) }; N],
            next: AtomicUsize::new(0),
        }
    }

    /// The remembered window (first page, end page) holding `page`, using it once.
    fn find(&self, page: u64) -> Option<(u64, u64)> {
        for slot in &self.slots {
            let mut now = slot.load(Relaxed);
            loop {
                let first = now >> (PAGE_BITS + USE_BITS);
                let end = first + ((now >> USE_BITS) & MAX_PAGES);
                if now & USES == 0 || page < first || page >= end {
                    break;
                }
                match slot.compare_exchange_weak(now, now - 1, Relaxed, Relaxed) {
                    Ok(_) => return Some((first, end)),
                    Err(there) => now = there,
                }
            }
        }
        None
    }

    fn remember(&self, first: u64, pages: u64) {
        if first >= FIRST_PAGES || pages == 0 || pages > MAX_PAGES {
            return;
        }
        let word = (first << (PAGE_BITS + USE_BITS)) | (pages << USE_BITS) | USES;
        // An empty or used-up slot, else the next in turn.
        for slot in &self.slots {
            let old = slot.load(Relaxed);
            if old & USES == 0 && slot.compare_exchange(old, word, Relaxed, Relaxed).is_ok() {
                return;
            }
        }
        self.slots[self.next.fetch_add(1, Relaxed) % N].store(word, Relaxed);
    }
}

/// Where this module's code bytes may be read.
static READABLE: Remembered<8> = Remembered::new();
/// Where `clzero` may write.
static WRITABLE: Remembered<32> = Remembered::new();

/// `VICTORY_CLZERO_ASK=1`: ask Windows every time, remember nothing.
fn asks_every_time() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CLZERO_ASK").is_some_and(|v| v == "1"))
}

fn readable(protect: u32) -> bool {
    protect & PAGE_GUARD == 0
        && matches!(
            protect & 0xff,
            PAGE_READONLY
                | PAGE_READWRITE
                | PAGE_WRITECOPY
                | PAGE_EXECUTE_READ
                | PAGE_EXECUTE_READWRITE
                | PAGE_EXECUTE_WRITECOPY
        )
}

fn writable(protect: u32) -> bool {
    protect & PAGE_GUARD == 0
        && matches!(
            protect & 0xff,
            PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
        )
}

/// A window of committed memory around `at` (start, end addresses, page-aligned) whose
/// protection `allows`; `None` where `at` is not such memory. At most [`MAX_PAGES`] pages of a
/// larger region.
fn window<const N: usize>(
    known: &Remembered<N>,
    at: usize,
    allows: fn(u32) -> bool,
) -> Option<(usize, usize)> {
    let page = (at / PAGE) as u64;
    let remember = !asks_every_time();
    if remember && let Some((first, end)) = known.find(page) {
        return Some((first as usize * PAGE, end as usize * PAGE));
    }
    QUERIES.fetch_add(1, Relaxed);
    // SAFETY: plain data, filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: asks about an address; writes only `info`.
    let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    if got == 0 || info.State != MEM_COMMIT || !allows(info.Protect) {
        return None;
    }
    let base = info.BaseAddress as usize;
    let first = ((base / PAGE) as u64).max(page.saturating_sub(MAX_PAGES / 2));
    let end = (((base + info.RegionSize) / PAGE) as u64).min(first + MAX_PAGES);
    if remember {
        known.remember(first, end - first);
    }
    Some((first as usize * PAGE, end as usize * PAGE))
}

/// Up to [`MAX_LEN`] bytes at `rip`, only as many as lie in readable memory, and how many.
fn code_at(rip: usize) -> Option<([u8; MAX_LEN], usize)> {
    let (_, mut end) = window(&READABLE, rip, readable)?;
    if end - rip < MAX_LEN
        && let Some((_, more)) = window(&READABLE, end, readable)
    {
        end = more;
    }
    let n = (end - rip).min(MAX_LEN);
    let mut bytes = [0; MAX_LEN];
    // SAFETY: those `n` bytes are committed, readable memory.
    unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, bytes.as_mut_ptr(), n) };
    Some((bytes, n))
}

// ---------------------------------------------------------------------------------------------
// In-place replacement, counters and the log.

/// Places where an in-place replacement failed: not tried again, so a repeat fault there takes
/// no lock. (A successful one changes the bytes, so the instruction is not seen there again.)
static FAILED: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];

fn failed_before(at: usize) -> bool {
    let start = (at ^ (at >> 7)) % FAILED.len();
    for i in 0..FAILED.len() {
        match FAILED[(start + i) % FAILED.len()].load(Relaxed) {
            0 => return false,
            there if there == at => return true,
            _ => {}
        }
    }
    // Full: no more replacements are tried.
    true
}

fn failed(at: usize) {
    let start = (at ^ (at >> 7)) % FAILED.len();
    for i in 0..FAILED.len() {
        let slot = &FAILED[(start + i) % FAILED.len()];
        match slot.compare_exchange(0, at, Relaxed, Relaxed) {
            Ok(_) => return,
            Err(there) if there == at => return,
            Err(_) => {}
        }
    }
}

/// After a replacement that took.
fn replaced() {
    #[cfg(feature = "diagnostics")]
    site_patch::sites::patched();
}

/// What was emulated, for the log and the counters.
#[derive(Clone, Copy)]
enum What {
    Clwb,
    Clzero,
    ClzeroLoop,
    Monitorx,
    Mwaitx,
    Rdpru,
    Rdpid,
    Extrq,
    Insertq,
}

impl What {
    fn name(self) -> &'static str {
        match self {
            What::Clwb => "clwb",
            What::Clzero => "clzero",
            What::ClzeroLoop => "clzero loop",
            What::Monitorx => "monitorx",
            What::Mwaitx => "mwaitx",
            What::Rdpru => "rdpru",
            What::Rdpid => "rdpid",
            What::Extrq => "extrq",
            What::Insertq => "insertq",
        }
    }

    #[cfg(feature = "diagnostics")]
    fn site(self) -> site_patch::sites::Kind {
        use site_patch::sites::Kind;
        match self {
            What::Clwb => Kind::Clwb,
            What::Clzero => Kind::Clzero,
            What::ClzeroLoop => Kind::ClzeroLoop,
            What::Monitorx => Kind::Monitorx,
            What::Mwaitx => Kind::Mwaitx,
            What::Rdpru => Kind::Rdpru,
            What::Rdpid => Kind::Other,
            What::Extrq | What::Insertq => Kind::Sse4a,
        }
    }
}

/// Kinds logged so far, one bit each.
static LOGGED: AtomicU32 = AtomicU32::new(0);
static EMULATED: AtomicU64 = AtomicU64::new(0);
static QUERIES: AtomicU64 = AtomicU64::new(0);
static ZEROED: AtomicU64 = AtomicU64::new(0);

fn emulated(at: usize, what: What) {
    let bit = 1 << what as u32;
    if LOGGED.load(Relaxed) & bit == 0 && LOGGED.fetch_or(bit, Relaxed) & bit == 0 {
        let address = format!("{at:#x}");
        tracing::warn!(
            address = %address,
            instruction = what.name(),
            "a console CPU instruction this CPU lacks: emulated (logged once)"
        );
    }
    #[cfg(feature = "diagnostics")]
    site_patch::sites::count(at, what.site());
    let n = EMULATED.fetch_add(1, Relaxed) + 1;
    if n >= 1 << 10 && n.is_power_of_two() {
        tracing::info!(
            "console CPU instructions emulated: {n}; memory queries: {}; bytes zeroed by clzero: {}",
            QUERIES.load(Relaxed),
            ZEROED.load(Relaxed)
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Carrying instructions out.

/// The general register numbered `n` as instructions encode it.
fn gpr(ctx: &mut CONTEXT, n: u8) -> &mut u64 {
    match n & 15 {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        _ => &mut ctx.R15,
    }
}

fn xmm(ctx: &mut CONTEXT) -> &mut [M128A; 16] {
    // SAFETY: exception contexts carry the floating-point state (`CONTEXT_FLOATING_POINT`);
    // every bit pattern of the union is valid plain data.
    unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters }
}

/// The low `length` bits (a 6-bit value, 0 meaning 64).
fn field_mask(length: u8) -> u64 {
    match length & 63 {
        0 => u64::MAX,
        n => (1 << n) - 1,
    }
}

/// Does the instruction at `ctx.Rip` if it is a console CPU instruction this CPU lacks, and
/// steps over it: `EXCEPTION_CONTINUE_EXECUTION` (-1) then; 0 ("not mine") with `ctx` and
/// memory untouched otherwise (an in-place replacement of the title's code aside).
///
/// # Safety
/// `ctx` is the faulting thread's context for the illegal-instruction exception now being
/// dispatched: `Rip` points at the first byte of the faulting instruction (prefixes included),
/// and its XMM registers are valid.
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip as usize;
    let Some((bytes, n)) = code_at(rip) else {
        return NOT_MINE;
    };
    let code = &bytes[..n];
    let Some((op, len)) = decode(code) else {
        // Run what is there now.
        return if replaced_meanwhile(code) {
            CONTINUE
        } else {
            NOT_MINE
        };
    };
    let what = match op {
        Op::Clzero { eax } => {
            if len == 3 {
                if let Some(end) = first_clzero_loop(code) {
                    // SAFETY: forwarded; `code` is that loop at `rip`.
                    return unsafe { clzero_loop(ctx, rip, code, end) };
                }
                if second_clzero_loop(rip, code) {
                    return NOT_MINE;
                }
            }
            let address = if eax {
                u64::from(ctx.Rax as u32)
            } else {
                ctx.Rax
            };
            let line = (address & !(LINE - 1)) as usize;
            if window(&WRITABLE, line, writable).is_none() {
                return NOT_MINE;
            }
            // SAFETY: a committed, writable line the title asked to zero.
            unsafe { std::ptr::write_bytes(line as *mut u8, 0, LINE as usize) };
            ZEROED.fetch_add(LINE, Relaxed);
            What::Clzero
        }
        Op::Monitorx | Op::Mwaitx => {
            let (kind, what) = match op {
                Op::Monitorx => (Wait::Monitorx, What::Monitorx),
                _ => (Wait::Mwaitx, What::Mwaitx),
            };
            if len == 3 && site_patch::patches_waits() && !failed_before(rip) {
                // SAFETY: the title's code stays mapped, and the replacement waits for
                // nothing, as the emulation does.
                if unsafe {
                    site_patch::patch(
                        rip,
                        [code[0], code[1], code[2]],
                        site_patch::wait_patch(kind),
                    )
                } {
                    replaced();
                } else {
                    failed(rip);
                }
            }
            if matches!(what, What::Mwaitx) {
                std::hint::spin_loop();
            }
            what
        }
        Op::Rdpru => {
            // ECX 0 is MPERF, 1 APERF: one counter for both, a core at its nominal frequency.
            let counter = if ctx.Rcx as u32 <= 1 {
                let mut now = 0i64;
                // SAFETY: writes `now`.
                unsafe {
                    windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut now)
                };
                now as u64
            } else {
                0
            };
            ctx.Rax = counter & 0xffff_ffff;
            ctx.Rdx = counter >> 32;
            What::Rdpru
        }
        Op::Rdpid(reg) => {
            // SAFETY: no preconditions.
            let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
            *gpr(ctx, reg) = u64::from(cpu);
            What::Rdpid
        }
        Op::Clwb => {
            if write_back_loop(rip, code) {
                return NOT_MINE;
            }
            // Memory is coherent here: nothing to write back.
            What::Clwb
        }
        Op::Extrq { xmm: x, field } => {
            let regs = xmm(ctx);
            let (length, index) = match field {
                Field::Given(length, index) => (length, index),
                Field::In(r) => (
                    regs[r as usize].Low as u8,
                    (regs[r as usize].Low >> 8) as u8,
                ),
            };
            let x = &mut regs[x as usize];
            x.Low = (x.Low >> (index & 63)) & field_mask(length);
            // Left undefined by the manual; zero, as AMD processors leave it.
            x.High = 0;
            What::Extrq
        }
        Op::Insertq { dst, src, field } => {
            let regs = xmm(ctx);
            let source = regs[src as usize];
            let (length, index) = match field {
                Field::Given(length, index) => (length, index),
                Field::In(_) => (source.High as u8, (source.High >> 8) as u8),
            };
            let (mask, at) = (field_mask(length), index & 63);
            // Bits past bit 63 (length + index over 64) are dropped.
            let d = &mut regs[dst as usize];
            d.Low = (d.Low & !(mask << at)) | ((source.Low & mask) << at);
            d.High = 0;
            What::Insertq
        }
    };
    ctx.Rip += len as u64;
    emulated(rip, what);
    CONTINUE
}

/// The 12-byte `clzero` loop at `rip` against register `end_reg`, run to its exit from the
/// current state in one exception where its memory is writable throughout (and within
/// [`LOOP_CAP`]); otherwise up to the first line that is not, leaving `Rip` at the `clzero`
/// for the thread to go on from (and fault there as the console would). Never steps over the
/// `clzero` alone, as [`site_patch::patch_clzero`] requires.
///
/// # Safety
/// As [`emulate`]; `code` is the loop's bytes at `rip`.
unsafe fn clzero_loop(ctx: &mut CONTEXT, rip: usize, code: &[u8], end_reg: u8) -> i32 {
    let start = ctx.Rax;
    let end = *gpr(ctx, end_reg);
    // Each pass zeroes the line holding rax, adds 64 and goes on while rax < end (unsigned).
    let passes = if end > start {
        (end - start).div_ceil(LINE)
    } else {
        1
    };
    let whole = passes.saturating_mul(LINE);
    let todo = whole.min(LOOP_CAP);
    let first = start & !(LINE - 1);
    let Some(mut room) = window(&WRITABLE, first as usize, writable) else {
        return NOT_MINE;
    };
    if site_patch::patches_clzero() && !failed_before(rip) {
        // SAFETY: the title's code stays mapped; no thread resumes inside the loop's later
        // bytes (this finishes the loop or leaves Rip at its start).
        if unsafe { site_patch::patch_clzero(rip, &code[..12]) } {
            replaced();
        } else {
            failed(rip);
        }
    }
    let mut done = 0;
    loop {
        // Writable windows are page-aligned and the block line-aligned: whole lines.
        let from = first + done;
        let to = (room.1 as u64).min(first + todo);
        // SAFETY: committed, writable memory the loop zeroes.
        unsafe { std::ptr::write_bytes(from as *mut u8, 0, (to - from) as usize) };
        done = to - first;
        if done == todo {
            break;
        }
        match window(&WRITABLE, (first + done) as usize, writable) {
            Some(next) => room = next,
            None => break,
        }
    }
    ZEROED.fetch_add(done, Relaxed);
    if done == whole {
        ctx.Rax = start + whole;
        // The compare's flags (they replace the add's); the others as they were.
        ctx.EFlags = (ctx.EFlags & !CMP_FLAGS) | cmp_flags(ctx.Rax, end);
        ctx.Rip += 12;
    } else {
        // Passes so far; the thread runs the clzero again at the next line.
        ctx.Rax = start + done;
    }
    emulated(rip, What::ClzeroLoop);
    CONTINUE
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualProtect,
    };

    const FLAGS: u32 = 0x202;
    const CF: u32 = 1;
    const PF: u32 = 1 << 2;
    const AF: u32 = 1 << 4;
    const ZF: u32 = 1 << 6;

    // Memory here is never freed: no address is used twice, so nothing remembered about one
    // goes stale under another test.

    /// Fresh committed read-write memory.
    fn fresh(len: usize) -> usize {
        // SAFETY: asks for new memory.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        assert!(!at.is_null());
        at as usize
    }

    fn protect(at: usize, len: usize, how: u32) {
        let mut old = 0;
        // SAFETY: memory of this test's own.
        assert_ne!(
            unsafe { VirtualProtect(at as *const _, len, how, &mut old) },
            0
        );
    }

    /// B: 0x3000 bytes of 0xAA, 4096-aligned.
    fn buffer() -> usize {
        let at = fresh(0x3000);
        // SAFETY: just committed.
        unsafe { std::ptr::write_bytes(at as *mut u8, 0xaa, 0x3000) };
        at
    }

    /// As [`buffer`], below 4 GiB.
    fn low_buffer() -> usize {
        let at = (0x1000_0000usize..0xf000_0000)
            .step_by(0x0100_0000)
            .find_map(|at| {
                // SAFETY: asks for new memory at that address, or fails.
                let got = unsafe {
                    VirtualAlloc(
                        at as *const _,
                        0x3000,
                        MEM_COMMIT | MEM_RESERVE,
                        PAGE_READWRITE,
                    )
                };
                (!got.is_null()).then_some(got as usize)
            })
            .expect("memory below 4 GiB");
        // SAFETY: just committed.
        unsafe { std::ptr::write_bytes(at as *mut u8, 0xaa, 0x3000) };
        at
    }

    fn bytes(at: usize, len: usize) -> &'static [u8] {
        // SAFETY: memory of these tests, never freed.
        unsafe { std::slice::from_raw_parts(at as *const u8, len) }
    }

    fn all(at: usize, len: usize, value: u8) -> bool {
        bytes(at, len).iter().all(|&b| b == value)
    }

    /// A context with every general register distinct.
    fn context() -> CONTEXT {
        // SAFETY: plain data.
        let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
        for n in 0..16 {
            *gpr(&mut ctx, n) = 0x1111_0000 + u64::from(n);
        }
        ctx.EFlags = FLAGS;
        for (n, x) in xmm(&mut ctx).iter_mut().enumerate() {
            *x = M128A {
                Low: 0x5000 + n as u64,
                High: 0x6000 + n as i64,
            };
        }
        ctx
    }

    /// The context as bytes, to compare whole.
    fn image(ctx: &CONTEXT) -> Vec<u8> {
        // SAFETY: plain data, read as bytes.
        unsafe {
            std::slice::from_raw_parts((ctx as *const CONTEXT).cast::<u8>(), size_of::<CONTEXT>())
        }
        .to_vec()
    }

    /// `ctx` is `before` with `change` made, and nothing else.
    fn changed(ctx: &CONTEXT, before: &CONTEXT, change: impl FnOnce(&mut CONTEXT)) {
        let mut want = *before;
        change(&mut want);
        assert!(
            image(ctx) == image(&want),
            "registers other than the instruction's changed"
        );
    }

    /// `code` at `at`, emulated: (result, context before).
    fn emulate_at(at: usize, code: &[u8], ctx: &mut CONTEXT) -> (i32, CONTEXT) {
        // SAFETY: memory of this test's own.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
        ctx.Rip = at as u64;
        let before = *ctx;
        // SAFETY: a context of the test's own; Rip at readable bytes.
        (unsafe { emulate(ctx) }, before)
    }

    /// `code` at offset 0x100 of a page of its own.
    fn run(code: &[u8], ctx: &mut CONTEXT) -> (i32, CONTEXT) {
        emulate_at(fresh(PAGE) + 0x100, code, ctx)
    }

    /// `code` ending at the end of a committed page whose next page is not committed.
    fn run_at_page_end(code: &[u8], ctx: &mut CONTEXT) -> (i32, CONTEXT) {
        // SAFETY: reserves two pages and commits the first.
        let at = unsafe {
            let at = VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE, PAGE_NOACCESS);
            assert!(!at.is_null());
            assert!(!VirtualAlloc(at, PAGE, MEM_COMMIT, PAGE_READWRITE).is_null());
            at as usize
        };
        emulate_at(at + PAGE - code.len(), code, ctx)
    }

    fn mine(code: &[u8], ctx: &mut CONTEXT) -> CONTEXT {
        let (r, before) = run(code, ctx);
        assert_eq!(r, CONTINUE, "{code:02x?}");
        before
    }

    fn not_mine(code: &[u8], ctx: &mut CONTEXT) {
        let (r, before) = run(code, ctx);
        assert_eq!(r, NOT_MINE, "{code:02x?}");
        changed(ctx, &before, |_| {});
    }

    fn flags(ctx: &CONTEXT) -> u32 {
        ctx.EFlags & CMP_FLAGS
    }

    #[test]
    fn d1_d2_d3_clzero_zeroes_one_line() {
        let b = buffer();
        let mut ctx = context();
        ctx.Rax = b as u64 + 0x47;
        let before = mine(&[0x0f, 0x01, 0xfc], &mut ctx);
        changed(&ctx, &before, |c| c.Rip += 3);
        assert!(all(b, 0x40, 0xaa) && all(b + 0x40, 0x40, 0) && all(b + 0x80, 0x2f80, 0xaa));

        // A CS override: ignored, but counted in the length.
        let b = buffer();
        let mut ctx = context();
        ctx.Rax = b as u64 + 0x80;
        let before = mine(&[0x2e, 0x0f, 0x01, 0xfc], &mut ctx);
        changed(&ctx, &before, |c| c.Rip += 4);
        assert!(all(b, 0x80, 0xaa) && all(b + 0x80, 0x40, 0) && all(b + 0xc0, 0x2f40, 0xaa));

        // Address size 32: EAX, zero-extended.
        let b = low_buffer();
        let mut ctx = context();
        ctx.Rax = 0xdead_0000_0000_0000 | (b as u64 + 0x10);
        let before = mine(&[0x67, 0x0f, 0x01, 0xfc], &mut ctx);
        changed(&ctx, &before, |c| c.Rip += 4);
        assert!(all(b, 0x40, 0) && all(b + 0x40, 0x2fc0, 0xaa));
    }

    #[test]
    fn d4_clzero_on_read_only_memory_is_not_mine() {
        let b = buffer();
        protect(b, PAGE, PAGE_READONLY);
        let mut ctx = context();
        ctx.Rax = b as u64;
        not_mine(&[0x0f, 0x01, 0xfc], &mut ctx);
        assert!(all(b, PAGE, 0xaa));
        // Nor where nothing is mapped.
        ctx.Rax = 0;
        not_mine(&[0x0f, 0x01, 0xfc], &mut ctx);
    }

    #[test]
    fn d5_d10_d43_clzero_alone_where_the_loop_shape_differs() {
        // add rax, 0x20: not the loop.
        let b = buffer();
        let mut ctx = context();
        ctx.Rax = b as u64;
        ctx.Rdx = b as u64 + 0x200;
        let before = mine(
            &[
                0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x20, 0x48, 0x39, 0xd0, 0x72, 0xf4,
            ],
            &mut ctx,
        );
        changed(&ctx, &before, |c| c.Rip += 3);
        assert!(all(b, 0x40, 0) && all(b + 0x40, 0x2fc0, 0xaa));

        // A 67 prefix: the jump would land past it, so one line.
        let b = low_buffer();
        let mut ctx = context();
        ctx.Rax = b as u64;
        ctx.Rdx = b as u64 + 0x200;
        let before = mine(
            &[
                0x67, 0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4,
            ],
            &mut ctx,
        );
        changed(&ctx, &before, |c| c.Rip += 4);
        assert!(all(b, 0x40, 0) && all(b + 0x40, 0x2fc0, 0xaa));

        // At the end of the page before an uncommitted one: nothing read past it.
        let b = buffer();
        let mut ctx = context();
        ctx.Rax = b as u64;
        let (r, before) = run_at_page_end(&[0x0f, 0x01, 0xfc], &mut ctx);
        assert_eq!(r, CONTINUE);
        changed(&ctx, &before, |c| c.Rip += 3);
        assert!(all(b, 0x40, 0) && all(b + 0x40, 0x40, 0xaa));
    }

    const LOOP_R10: [u8; 12] = [
        0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd0, 0x72, 0xf4,
    ];
    const LOOP_RDX: [u8; 12] = [
        0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x72, 0xf4,
    ];
    const LOOP_R11: [u8; 12] = [
        0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, 0x4c, 0x39, 0xd8, 0x72, 0xf4,
    ];

    #[test]
    fn d6_d7_d8_a_clzero_loop_runs_to_its_exit() {
        let b = buffer() as u64;
        let mut ctx = context();
        ctx.EFlags = FLAGS | CF | AF;
        (ctx.Rax, ctx.R10) = (b, b + 0x100);
        let before = mine(&LOOP_R10, &mut ctx);
        changed(&ctx, &before, |c| {
            c.Rip += 12;
            c.Rax = b + 0x100;
            c.EFlags = FLAGS | ZF | PF;
        });
        assert!(all(b as usize, 0x100, 0) && all(b as usize + 0x100, 0x2f00, 0xaa));

        let b = buffer() as u64;
        let mut ctx = context();
        (ctx.Rax, ctx.Rdx) = (b + 0x10, b + 0x81);
        let before = mine(&LOOP_RDX, &mut ctx);
        changed(&ctx, &before, |c| {
            c.Rip += 12;
            c.Rax = b + 0x90;
            c.EFlags = FLAGS | PF | AF;
        });
        assert!(all(b as usize, 0x80, 0) && all(b as usize + 0x80, 0x2f80, 0xaa));

        // The end below the start: one pass.
        let b = buffer() as u64;
        let mut ctx = context();
        ctx.EFlags = FLAGS | CMP_FLAGS;
        (ctx.Rax, ctx.R11) = (b + 0x40, b);
        let before = mine(&LOOP_R11, &mut ctx);
        changed(&ctx, &before, |c| {
            c.Rip += 12;
            c.Rax = b + 0x80;
            c.EFlags = FLAGS;
        });
        assert!(
            all(b as usize, 0x40, 0xaa)
                && all(b as usize + 0x40, 0x40, 0)
                && all(b as usize + 0x80, 0x2f80, 0xaa)
        );
    }

    #[test]
    fn d9_a_clzero_loop_stops_before_memory_it_cannot_write() {
        let b = buffer() as u64;
        protect(b as usize + 0x2000, PAGE, PAGE_READONLY);
        let mut ctx = context();
        (ctx.Rax, ctx.R10) = (b, b + 0x3000);
        let before = mine(&LOOP_R10, &mut ctx);
        changed(&ctx, &before, |c| c.Rax = b + 0x2000);
        assert!(all(b as usize, 0x2000, 0) && all(b as usize + 0x2000, PAGE, 0xaa));
        // Again from there (the loop as it was, not replaced): the first line cannot be written.
        // SAFETY: memory of this test's own.
        unsafe { std::ptr::copy_nonoverlapping(LOOP_R10.as_ptr(), ctx.Rip as *mut u8, 12) };
        let before = ctx;
        // SAFETY: as in `emulate_at`; Rip still at the loop.
        assert_eq!(unsafe { emulate(&mut ctx) }, NOT_MINE);
        changed(&ctx, &before, |_| {});
    }

    #[test]
    fn a_clzero_loop_over_two_regions_finishes_in_one_exception() {
        let b = buffer() as u64;
        // Writable both, but two regions to Windows.
        protect(b as usize + PAGE, PAGE, PAGE_EXECUTE_READWRITE);
        let mut ctx = context();
        (ctx.Rax, ctx.Rdx) = (b + 0x20, b + 0x2000);
        let before = mine(&LOOP_RDX, &mut ctx);
        assert_eq!((ctx.Rip, ctx.Rax), (before.Rip + 12, b + 0x2020));
        assert_eq!(flags(&ctx), cmp_flags(b + 0x2020, b + 0x2000));
        assert!(all(b as usize, 0x2000, 0) && all(b as usize + 0x2000, PAGE, 0xaa));
    }

    #[test]
    fn d11_the_second_clzero_loop_is_left_to_the_fallback() {
        let b = buffer() as u64;
        let code = [
            0x4c, 0x89, 0xd0, 0x49, 0x83, 0xc2, 0x40, 0x0f, 0x01, 0xfc, 0x4d, 0x39, 0xda, 0x72,
            0xf1,
        ];
        let page = fresh(PAGE) + 0x100;
        // SAFETY: memory of this test's own.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len()) };
        let mut ctx = context();
        (ctx.Rax, ctx.R10, ctx.R11) = (b, b + 0x40, b + 0x100);
        ctx.Rip = page as u64 + 7;
        let before = ctx;
        // SAFETY: a context of the test's own.
        assert_eq!(unsafe { emulate(&mut ctx) }, NOT_MINE);
        changed(&ctx, &before, |_| {});
        assert!(all(b as usize, 0x3000, 0xaa));
    }

    #[test]
    fn d12_d13_waits_do_nothing_and_are_replaced() {
        let page = fresh(PAGE);
        for (code, patch, at) in [
            ([0x0f, 0x01, 0xfa], [0x0f, 0x1f, 0x00], page + 0x200),
            ([0x0f, 0x01, 0xfb], [0xf3, 0x90, 0x90], page + 0x203),
            // Over the end of its sixteen bytes: emulated each time, never replaced.
            ([0x0f, 0x01, 0xfa], [0x0f, 0x01, 0xfa], page + 0x21e),
        ] {
            let mut ctx = context();
            let (r, before) = emulate_at(at, &code, &mut ctx);
            assert_eq!(r, CONTINUE);
            changed(&ctx, &before, |c| c.Rip += 3);
            let now = if site_patch::patches_waits() {
                patch
            } else {
                code
            };
            assert_eq!(bytes(at, 3), now);
            // A thread that faulted there before the replacement: runs what is there now.
            if now != code {
                let mut ctx = context();
                ctx.Rip = at as u64;
                let before = ctx;
                // SAFETY: a context of the test's own.
                assert_eq!(unsafe { emulate(&mut ctx) }, CONTINUE);
                changed(&ctx, &before, |_| {});
            }
        }
    }

    #[test]
    fn d14_d15_d16_rdpru_reads_one_counter_for_both() {
        let mut last = 0;
        for rcx in [0, 0xffff_ffff_0000_0001, 1, 0] {
            let mut ctx = context();
            ctx.Rcx = rcx;
            let before = mine(&[0x0f, 0x01, 0xfd], &mut ctx);
            assert!(ctx.Rax >> 32 == 0 && ctx.Rdx >> 32 == 0);
            let counter = ctx.Rdx << 32 | ctx.Rax;
            assert!(counter >= last && counter > 0);
            last = counter;
            changed(&ctx, &before, |c| {
                c.Rip += 3;
                (c.Rax, c.Rdx) = (counter & 0xffff_ffff, counter >> 32);
            });
        }
        let mut ctx = context();
        ctx.Rcx = 2;
        let before = mine(&[0x0f, 0x01, 0xfd], &mut ctx);
        changed(&ctx, &before, |c| {
            c.Rip += 3;
            (c.Rax, c.Rdx) = (0, 0);
        });
    }

    #[test]
    fn d17_d18_d19_rdpid_writes_the_processor_number() {
        let mut ctx = context();
        let before = mine(&[0xf3, 0x0f, 0xc7, 0xf8], &mut ctx);
        let cpu = ctx.Rax;
        assert!(cpu < 64);
        changed(&ctx, &before, |c| (c.Rip, c.Rax) = (c.Rip + 4, cpu));

        let mut ctx = context();
        let before = mine(&[0xf3, 0x41, 0x0f, 0xc7, 0xfb], &mut ctx);
        let cpu = ctx.R11;
        assert!(cpu < 64);
        changed(&ctx, &before, |c| (c.Rip, c.R11) = (c.Rip + 5, cpu));

        not_mine(&[0xf3, 0x0f, 0xc7, 0x38], &mut context());
        // Without F3: rdseed.
        not_mine(&[0x0f, 0xc7, 0xf8], &mut context());
    }

    #[test]
    fn d20_to_d29_clwb_does_nothing_for_its_length() {
        for (code, len) in [
            (&[0x66, 0x0f, 0xae, 0x30][..], 4),
            (&[0x66, 0x41, 0x0f, 0xae, 0x31], 5),
            (&[0x66, 0x0f, 0xae, 0x34, 0x24], 5),
            (&[0x66, 0x0f, 0xae, 0xb4, 0x24, 0x80, 0x00, 0x00, 0x00], 9),
            (&[0x66, 0x0f, 0xae, 0x34, 0x25, 0x00, 0x10, 0x00, 0x00], 9),
            (&[0x66, 0x0f, 0xae, 0x35, 0xf0, 0xff, 0xff, 0xff], 8),
            // mod 01 with a disp8; r13 as SIB base with mod 00 is still "no base, disp32".
            (&[0x66, 0x0f, 0xae, 0x70, 0x08], 5),
            (&[0x66, 0x43, 0x0f, 0xae, 0x34, 0x2d, 0, 0, 0, 0], 10),
        ] {
            let mut ctx = context();
            // An address that is not mapped: never touched.
            ctx.Rax = 8;
            let before = mine(code, &mut ctx);
            changed(&ctx, &before, |c| c.Rip += len);
        }
        not_mine(&[0x66, 0x0f, 0xae, 0x38], &mut context());
        not_mine(&[0x0f, 0xae, 0x30], &mut context());
        not_mine(&[0x66, 0x0f, 0xae, 0xf0], &mut context());
        // The write-back loop: left to the fallback, which finishes it whole.
        not_mine(
            &[
                0x66, 0x0f, 0xae, 0x30, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xc8, 0x76, 0xf3,
            ],
            &mut context(),
        );
        not_mine(
            &[
                0x66, 0x41, 0x0f, 0xae, 0x31, 0x49, 0x83, 0xc1, 0x40, 0x4d, 0x39, 0xc1, 0x76, 0xf2,
            ],
            &mut context(),
        );
    }

    fn set(ctx: &mut CONTEXT, n: usize, low: u64, high: u64) {
        xmm(ctx)[n] = M128A {
            Low: low,
            High: high as i64,
        };
    }

    /// `code` on `ctx`: the result's register `dst` is (`low`, 0), all else as before.
    fn sse4a(code: &[u8], mut ctx: CONTEXT, dst: usize, low: u64) {
        let before = mine(code, &mut ctx);
        changed(&ctx, &before, |c| {
            c.Rip += code.len() as u64;
            set(c, dst, low, 0);
        });
    }

    #[test]
    fn d30_to_d34_insertq() {
        let mut ctx = context();
        set(&mut ctx, 14, 0x1111_2222_3333_4444, 0x5555_5555_5555_5555);
        set(&mut ctx, 13, 0xaaaa_bbbb_cccc_dddd, 0x77);
        sse4a(
            &[0xf2, 0x45, 0x0f, 0x78, 0xf5, 0x10, 0x10],
            ctx,
            14,
            0x1111_2222_dddd_4444,
        );

        let mut ctx = context();
        set(&mut ctx, 0, 0xab, 0x99);
        sse4a(&[0xf2, 0x0f, 0x78, 0xc0, 0x08, 0x08], ctx, 0, 0xabab);

        let mut ctx = context();
        set(&mut ctx, 8, u64::MAX, 1);
        set(&mut ctx, 7, 0x12_3456, 2);
        sse4a(
            &[0xf2, 0x44, 0x0f, 0x78, 0xc7, 0x18, 0x00],
            ctx,
            8,
            0xffff_ffff_ff12_3456,
        );

        // Length 0 is 64.
        let mut ctx = context();
        set(&mut ctx, 1, 0x0123_4567_89ab_cdef, 3);
        sse4a(
            &[0xf2, 0x0f, 0x78, 0xc1, 0x00, 0x00],
            ctx,
            0,
            0x0123_4567_89ab_cdef,
        );

        // Fields from the source's high quadword.
        let mut ctx = context();
        set(&mut ctx, 0, 0, 0x44);
        set(&mut ctx, 1, 0xff, 0x0408);
        sse4a(&[0xf2, 0x0f, 0x79, 0xc1], ctx, 0, 0x0ff0);

        // Past bit 63: dropped.
        let mut ctx = context();
        set(&mut ctx, 0, 0, 0);
        set(&mut ctx, 1, 0xffff, 0);
        sse4a(&[0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x3c], ctx, 0, 0xf << 60);
    }

    #[test]
    fn d35_to_d40_extrq_and_what_is_not() {
        let mut ctx = context();
        set(&mut ctx, 1, 0x0123_4567_89ab_cdef, 0x55);
        sse4a(&[0x66, 0x0f, 0x78, 0xc1, 0x0c, 0x08], ctx, 1, 0xbcd);

        let mut ctx = context();
        set(&mut ctx, 0, 0xa_0000_0000, 0x55);
        set(&mut ctx, 2, 0x2004, 0x66);
        sse4a(&[0x66, 0x0f, 0x79, 0xc2], ctx, 0, 0xa);

        let mut ctx = context();
        set(&mut ctx, 15, 0x8000_0000_0000_0001, 0x55);
        sse4a(&[0x66, 0x41, 0x0f, 0x78, 0xc7, 0x00, 0x3f], ctx, 15, 1);

        not_mine(&[0x66, 0x0f, 0x78, 0xc9, 0x08, 0x08], &mut context());
        not_mine(&[0xf3, 0x0f, 0x78, 0xc1, 0x08, 0x08], &mut context());
        not_mine(&[0x0f, 0x79, 0xc1], &mut context());
        not_mine(&[0x66, 0xf2, 0x0f, 0x79, 0xc1], &mut context());
        // Memory forms.
        not_mine(&[0xf2, 0x0f, 0x79, 0x01], &mut context());
        // The immediates past the end of readable memory.
        let mut ctx = context();
        let (r, before) = run_at_page_end(&[0xf2, 0x0f, 0x78, 0xc1, 0x08], &mut ctx);
        assert_eq!(r, NOT_MINE);
        changed(&ctx, &before, |_| {});
    }

    #[test]
    fn d41_d42_other_instructions_are_not_mine() {
        not_mine(&[0x0f, 0x0b], &mut context());
        not_mine(&[0x48, 0x8b, 0x01], &mut context());
        not_mine(&[0xf0, 0x0f, 0x01, 0xfc], &mut context());
        // Nothing readable at Rip.
        let mut ctx = context();
        ctx.Rip = 0x10;
        let before = ctx;
        // SAFETY: a context of the test's own.
        assert_eq!(unsafe { emulate(&mut ctx) }, NOT_MINE);
        changed(&ctx, &before, |_| {});
    }

    #[test]
    fn decoding_lengths_and_prefixes() {
        let d = |code: &[u8]| decode(code);
        assert_eq!(d(&[0x0f, 0x01, 0xfc]), Some((Op::Clzero { eax: false }, 3)));
        assert_eq!(
            d(&[0x3e, 0x67, 0x0f, 0x01, 0xfc]),
            Some((Op::Clzero { eax: true }, 5))
        );
        assert_eq!(d(&[0x64, 0x0f, 0x01, 0xfc]), None, "a segment base");
        assert_eq!(d(&[0x64, 0x0f, 0x01, 0xfa]), Some((Op::Monitorx, 4)));
        assert_eq!(d(&[0x48, 0x0f, 0x01, 0xfc]), None);
        assert_eq!(d(&[0x0f, 0x01, 0xf9]), None, "rdtscp");
        // A REX not right before the opcode does not count.
        assert_eq!(
            d(&[0xf3, 0x41, 0x2e, 0x0f, 0xc7, 0xfb]),
            Some((Op::Rdpid(3), 6))
        );
        assert_eq!(d(&[0x41, 0x66, 0x0f, 0xae, 0x31]), Some((Op::Clwb, 5)));
        // More than fifteen bytes.
        let mut long = vec![0x2e; 11];
        long.extend([0x66, 0x0f, 0xae, 0x30]);
        assert_eq!(d(&long), Some((Op::Clwb, 15)));
        long.insert(0, 0x2e);
        assert_eq!(d(&long), None);
        assert_eq!(
            d(&[0xf2, 0x45, 0x0f, 0x79, 0xf5]),
            Some((
                Op::Insertq {
                    dst: 14,
                    src: 13,
                    field: Field::In(13)
                },
                5
            ))
        );
        assert_eq!(
            d(&[0x66, 0x44, 0x0f, 0x79, 0xc2]),
            Some((
                Op::Extrq {
                    xmm: 8,
                    field: Field::In(2)
                },
                5
            ))
        );
        assert_eq!(d(&[0x0f, 0x01]), None);
    }

    #[test]
    fn remembered_answers_run_out() {
        let known: Remembered<2> = Remembered::new();
        assert_eq!(known.find(5), None);
        known.remember(4, 3);
        for _ in 0..USES {
            assert_eq!(known.find(6), Some((4, 7)));
        }
        assert_eq!(known.find(6), None, "asked again after its uses");
        assert_eq!(known.find(7), None);
        known.remember(FIRST_PAGES - 1, MAX_PAGES);
        assert_eq!(
            known.find(FIRST_PAGES + MAX_PAGES - 2),
            Some((FIRST_PAGES - 1, FIRST_PAGES - 1 + MAX_PAGES))
        );
        // Three windows in two slots: the oldest gives way.
        known.remember(100, 1);
        known.remember(200, 1);
        assert_eq!(known.find(200), Some((200, 201)));
    }
}
