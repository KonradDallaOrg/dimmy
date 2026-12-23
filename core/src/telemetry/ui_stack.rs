//! What the UI thread was doing when it stopped answering.
//!
//! The host's watchdog runs on its own thread, so an ordinary stack trace
//! would show the watchdog. This stops the UI thread for the time of one
//! memory copy, takes its registers and its stack, lets it go, and walks
//! the COPY.
//!
//! While the thread is stopped nothing here may allocate or take a lock:
//! the stopped thread can own the heap or loader lock, and waiting for it
//! would freeze the app for good, recording included. Names are looked up
//! after it runs again.
//!
//! A frame is `module!function`, or `module+0xoffset` when the function
//! has no exported name (the uploaded symbols resolve it). No memory
//! content, argument or path leaves this file.

use std::sync::Mutex;

const MAX_FRAMES: usize = 64;

static UI_THREAD: Mutex<Option<imp::Thread>> = Mutex::new(None);

/// Remember the calling thread as the UI thread.
pub fn register_current_thread() {
    let mut slot = UI_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    *slot = imp::Thread::current();
}

/// The UI thread's frames, innermost first. Empty when no thread is
/// registered or the platform has no walker.
pub fn capture() -> Vec<String> {
    let slot = UI_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    let frames = slot.as_ref().map(imp::Thread::frames).unwrap_or_default();
    assert!(frames.len() <= MAX_FRAMES);
    frames
}

/// The name that groups one kind of hang across versions: the first frame
/// of ours that has a name, else the first named frame.
pub fn group_key(frames: &[String]) -> &str {
    let named = |f: &&String| f.contains('!');
    frames
        .iter()
        .filter(named)
        .find(|f| is_ours(f))
        .or_else(|| frames.iter().find(named))
        .map(String::as_str)
        .unwrap_or("unknown")
}

pub fn is_ours(frame: &str) -> bool {
    frame
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("dimmy"))
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
mod imp {
    use super::MAX_FRAMES;
    use std::ffi::CStr;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HANDLE, HMODULE};
    use windows::Win32::System::Diagnostics::Debug::{
        GetThreadContext, RtlLookupFunctionEntry, RtlVirtualUnwind, CONTEXT, CONTEXT_FULL_AMD64,
        RTL_VIRTUAL_UNWIND_HANDLER_TYPE,
    };
    use windows::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };
    use windows::Win32::System::Threading::{
        GetCurrentThreadId, GetCurrentThreadStackLimits, OpenThread, ResumeThread, SuspendThread,
        THREAD_GET_CONTEXT, THREAD_SUSPEND_RESUME,
    };

    /// Zeroed room after the copied stack: an unwind that reads past the
    /// last frame reads zeros and ends.
    const TAIL: usize = 64 * 1024;

    pub struct Thread {
        /// `HANDLE` as an integer: the pointer type is not `Send`. Kept for
        /// the life of the process.
        handle: isize,
        id: u32,
        stack_low: usize,
        stack_high: usize,
    }

    /// The API wants 16-byte alignment, which the binding does not state.
    #[repr(C, align(16))]
    struct Context(CONTEXT);

    impl Thread {
        pub fn current() -> Option<Self> {
            // SAFETY: plain queries about the calling thread.
            unsafe {
                let id = GetCurrentThreadId();
                let handle =
                    OpenThread(THREAD_GET_CONTEXT | THREAD_SUSPEND_RESUME, false, id).ok()?;
                let (mut stack_low, mut stack_high) = (0usize, 0usize);
                GetCurrentThreadStackLimits(&mut stack_low, &mut stack_high);
                assert!(stack_high > stack_low, "a thread has a stack");
                Some(Self {
                    handle: handle.0 as isize,
                    id,
                    stack_low,
                    stack_high,
                })
            }
        }

        pub fn frames(&self) -> Vec<String> {
            // SAFETY: no side effects.
            if unsafe { GetCurrentThreadId() } == self.id {
                return Vec::new(); // a thread cannot stop itself and go on
            }
            let words = (self.stack_high - self.stack_low + TAIL) / 8;
            let mut copy = vec![0u64; words];
            // SAFETY: CONTEXT is plain data, all zeros is a valid value.
            let mut ctx = Context(unsafe { std::mem::zeroed() });
            ctx.0.ContextFlags = CONTEXT_FULL_AMD64;
            let handle = HANDLE(self.handle as *mut _);

            // SAFETY: from here to ResumeThread, no allocation and no lock
            // (module doc). The copied range is the stopped thread's own
            // committed stack: [Rsp, top), checked against its limits.
            let sp = unsafe {
                if SuspendThread(handle) == u32::MAX {
                    return Vec::new();
                }
                let mut sp = 0usize;
                if GetThreadContext(handle, &mut ctx.0).is_ok() {
                    let rsp = ctx.0.Rsp as usize;
                    if rsp >= self.stack_low && rsp < self.stack_high && rsp.is_multiple_of(8) {
                        std::ptr::copy_nonoverlapping(
                            rsp as *const u64,
                            copy.as_mut_ptr(),
                            (self.stack_high - rsp) / 8,
                        );
                        sp = rsp;
                    }
                }
                ResumeThread(handle);
                sp
            };
            if sp == 0 {
                return Vec::new();
            }
            walk(&mut ctx.0, &copy, sp, self.stack_high)
        }
    }

    /// Unwind over the copy. Every register that points into the real stack
    /// is moved to the same place in the copy, after each step too, because
    /// saved frame pointers come back with their real values.
    fn walk(ctx: &mut CONTEXT, copy: &[u64], sp: usize, high: usize) -> Vec<String> {
        let base = copy.as_ptr() as usize;
        let end = base + (high - sp);
        let relocate = |ctx: &mut CONTEXT| {
            for r in [
                &mut ctx.Rsp,
                &mut ctx.Rbp,
                &mut ctx.Rbx,
                &mut ctx.Rsi,
                &mut ctx.Rdi,
                &mut ctx.R12,
                &mut ctx.R13,
                &mut ctx.R14,
                &mut ctx.R15,
            ] {
                let v = *r as usize;
                if v >= sp && v < high {
                    *r = (base + (v - sp)) as u64;
                }
            }
        };
        relocate(ctx);

        let mut out = Vec::new();
        while out.len() < MAX_FRAMES && ctx.Rip != 0 {
            let rsp = ctx.Rsp as usize;
            if rsp < base || rsp >= end || !rsp.is_multiple_of(8) {
                break;
            }
            // A return address points after the call; step back into it.
            let pc = if out.is_empty() { ctx.Rip } else { ctx.Rip - 1 };
            let mut image = 0u64;
            // SAFETY: a lookup by address; null for a leaf function.
            let entry = unsafe { RtlLookupFunctionEntry(pc, &mut image, None) };
            // SAFETY: a non-null entry belongs to code that is loaded.
            let begin = (!entry.is_null()).then(|| unsafe { (*entry).BeginAddress });
            out.push(describe(pc as usize, begin));
            if entry.is_null() {
                // Leaf: the return address is on top of the stack.
                ctx.Rip = copy[(rsp - base) / 8];
                ctx.Rsp += 8;
            } else {
                let mut handler = std::ptr::null_mut();
                let mut frame = 0u64;
                // SAFETY: Rsp was checked to be inside the copy, which has
                // TAIL zeros after it; the entry matches pc.
                unsafe {
                    RtlVirtualUnwind(
                        RTL_VIRTUAL_UNWIND_HANDLER_TYPE(0),
                        image,
                        pc,
                        entry,
                        ctx,
                        &mut handler,
                        &mut frame,
                        None,
                    );
                }
                relocate(ctx);
                if ctx.Rsp as usize <= rsp {
                    break; // no progress
                }
            }
        }
        out
    }

    fn describe(pc: usize, begin: Option<u32>) -> String {
        let mut module = HMODULE::default();
        // SAFETY: with FROM_ADDRESS the "name" is any address.
        let found = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(pc as *const u16),
                &mut module,
            )
        };
        if found.is_err() {
            return "managed code".to_string(); // JIT-compiled C#
        }
        let mut path = [0u16; 1024];
        // SAFETY: the handle is the one just returned.
        let n = unsafe { GetModuleFileNameW(Some(module), &mut path) } as usize;
        let path = String::from_utf16_lossy(&path[..n]);
        let name = path.rsplit('\\').next().unwrap_or("unknown");
        let rva = (pc - module.0 as usize) as u32;
        // SAFETY: the module is loaded, so its headers are mapped.
        match unsafe { export_name(module.0 as usize, rva, begin) } {
            Some(f) => format!("{name}!{f}"),
            None => format!("{name}+0x{rva:x}"),
        }
    }

    /// The exported function that starts at `begin`. A leaf has no start on
    /// record (a system-call stub): then the nearest export before `rva`.
    ///
    /// # Safety
    /// `base` is the base of a loaded PE image.
    unsafe fn export_name(base: usize, rva: u32, begin: Option<u32>) -> Option<String> {
        let u32_at = |off: usize| std::ptr::read_unaligned((base + off) as *const u32);
        let u16_at = |off: usize| std::ptr::read_unaligned((base + off) as *const u16);
        const EXPORT_DIR_IN_PE64: usize = 24 + 112;
        let pe = u32_at(0x3c) as usize;
        let dir = u32_at(pe + EXPORT_DIR_IN_PE64) as usize;
        if dir == 0 {
            return None;
        }
        let names = u32_at(dir + 24) as usize;
        let (funcs, name_ptrs, ordinals) = (
            u32_at(dir + 28) as usize,
            u32_at(dir + 32) as usize,
            u32_at(dir + 36) as usize,
        );
        let mut best: Option<(u32, usize)> = None;
        for i in 0..names {
            let f = u32_at(funcs + 4 * u16_at(ordinals + 2 * i) as usize);
            let fits = match begin {
                Some(b) => f == b,
                None => f <= rva,
            };
            if fits && best.is_none_or(|(b, _)| f > b) {
                best = Some((f, i));
            }
        }
        let (_, i) = best?;
        let name = CStr::from_ptr((base + u32_at(name_ptrs + 4 * i) as usize) as *const _);
        Some(name.to_string_lossy().into_owned())
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod imp {
    use super::MAX_FRAMES;
    use std::ffi::{c_void, CStr};

    const ARM_THREAD_STATE64: i32 = 6;
    /// `arm_thread_state64_t`: x0-x28, fp, lr, sp, pc, then cpsr + flags.
    const STATE_U64S: usize = 34;
    const FP: usize = 29;
    const LR: usize = 30;
    const SP: usize = 31;
    const PC: usize = 32;
    /// System frameworks sign return addresses in the bits above the
    /// 47-bit user address space.
    const ADDRESS_MASK: u64 = (1 << 47) - 1;

    extern "C" {
        fn thread_suspend(thread: u32) -> i32;
        fn thread_resume(thread: u32) -> i32;
        fn thread_get_state(thread: u32, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
    }

    pub struct Thread {
        port: u32,
        stack_low: usize,
        stack_high: usize,
    }

    impl Thread {
        pub fn current() -> Option<Self> {
            // SAFETY: plain queries about the calling thread.
            unsafe {
                let me = libc::pthread_self();
                let stack_high = libc::pthread_get_stackaddr_np(me) as usize;
                let size = libc::pthread_get_stacksize_np(me);
                assert!(size > 0 && stack_high > size, "a thread has a stack");
                Some(Self {
                    port: libc::pthread_mach_thread_np(me),
                    stack_low: stack_high - size,
                    stack_high,
                })
            }
        }

        pub fn frames(&self) -> Vec<String> {
            // SAFETY: no side effects.
            if unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) } == self.port {
                return Vec::new(); // a thread cannot stop itself and go on
            }
            let mut copy = vec![0u64; (self.stack_high - self.stack_low) / 8];
            let mut state = [0u64; STATE_U64S];
            let mut count = (STATE_U64S * 2) as u32;

            // SAFETY: from here to thread_resume, no allocation and no lock
            // (module doc). The copied range is the stopped thread's own
            // stack: [sp, top), checked against its limits.
            let sp = unsafe {
                if thread_suspend(self.port) != 0 {
                    return Vec::new();
                }
                let mut sp = 0usize;
                let rc = thread_get_state(
                    self.port,
                    ARM_THREAD_STATE64,
                    state.as_mut_ptr().cast(),
                    &mut count,
                );
                let at = state[SP] as usize;
                if rc == 0 && at >= self.stack_low && at < self.stack_high && at.is_multiple_of(8) {
                    std::ptr::copy_nonoverlapping(
                        at as *const u64,
                        copy.as_mut_ptr(),
                        (self.stack_high - at) / 8,
                    );
                    sp = at;
                }
                thread_resume(self.port);
                sp
            };
            if sp == 0 {
                return Vec::new();
            }
            addresses(&copy, sp, self.stack_high, &state)
                .into_iter()
                .map(describe)
                .collect()
        }
    }

    /// Follow the frame-pointer chain through the copy.
    fn addresses(copy: &[u64], sp: usize, high: usize, state: &[u64; STATE_U64S]) -> Vec<usize> {
        let word = |addr: usize| copy[(addr - sp) / 8];
        let clean = |v: u64| (v & ADDRESS_MASK) as usize;
        let mut out = vec![clean(state[PC])];
        let mut fp = clean(state[FP]);
        // A system-call stub makes no frame: its caller is only in LR.
        let lr = clean(state[LR]);
        let in_stack = |a: usize| a >= sp && a + 16 <= high && a.is_multiple_of(8);
        if in_stack(fp) && lr != 0 && clean(word(fp + 8)) != lr {
            out.push(lr);
        }
        while out.len() < MAX_FRAMES && in_stack(fp) {
            let ret = clean(word(fp + 8));
            if ret == 0 {
                break;
            }
            out.push(ret);
            let next = clean(word(fp));
            if next <= fp {
                break; // no progress
            }
            fp = next;
        }
        out
    }

    fn describe(pc: usize) -> String {
        // SAFETY: dladdr takes any address and fills plain data; the strings
        // it returns live as long as the image.
        unsafe {
            let mut info: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(pc as *const c_void, &mut info) == 0 || info.dli_fname.is_null() {
                return "unknown code".to_string();
            }
            let path = CStr::from_ptr(info.dli_fname).to_string_lossy();
            let name = path.rsplit('/').next().unwrap_or("unknown");
            if info.dli_sname.is_null() {
                return format!("{name}+0x{:x}", pc - info.dli_fbase as usize);
            }
            format!(
                "{name}!{}",
                CStr::from_ptr(info.dli_sname).to_string_lossy()
            )
        }
    }
}

#[cfg(not(any(
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
)))]
mod imp {
    pub struct Thread;

    impl Thread {
        pub fn current() -> Option<Self> {
            None
        }

        pub fn frames(&self) -> Vec<String> {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(frames: &[&str]) -> Vec<String> {
        frames.iter().map(|f| f.to_string()).collect()
    }

    #[test]
    fn a_hang_is_grouped_by_our_own_function_first() {
        let frames = v(&[
            "ntdll.dll!NtWaitForSingleObject",
            "dimmy_lib.dll+0x1234",
            "dimmy_lib.dll!dimmy_meeting_stop",
            "managed code",
        ]);
        assert_eq!(group_key(&frames), "dimmy_lib.dll!dimmy_meeting_stop");
        assert_eq!(
            group_key(&v(&["managed code", "ntdll.dll!NtReadFile"])),
            "ntdll.dll!NtReadFile"
        );
        assert_eq!(group_key(&[]), "unknown");
    }

    /// The real thing: another thread that sleeps, stopped, copied, walked
    /// and let go, many times over. It must still answer afterwards.
    #[cfg(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    #[test]
    fn a_blocked_thread_is_walked_and_keeps_running() {
        use std::sync::mpsc;
        let (ready_tx, ready_rx) = mpsc::channel();
        let (quit_tx, quit_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        let blocked = std::thread::spawn(move || {
            ready_tx.send(imp::Thread::current().unwrap()).unwrap();
            quit_rx.recv().unwrap();
            done_tx.send(7).unwrap();
        });
        let thread = ready_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));

        let first = thread.frames();
        assert!(first.len() >= 4, "too short: {first:?}");
        assert!(first[0].contains('!'), "the wait has a name: {first:?}");
        for f in &first {
            assert!(!f.contains('\\') && !f.contains('/'), "a path leaked: {f}");
        }
        for _ in 0..200 {
            assert_eq!(thread.frames(), first, "a blocked stack does not change");
        }

        quit_tx.send(()).unwrap();
        let answer = done_rx.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(answer, Ok(7), "the thread runs on");
        blocked.join().unwrap();
    }

    #[test]
    fn the_calling_thread_is_never_stopped() {
        register_current_thread();
        assert!(capture().is_empty());
    }
}
