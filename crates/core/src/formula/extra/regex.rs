//! Excel's REGEX functions use PCRE2. Compiled (and JIT-compiled) patterns are
//! immutable and shared across threads; match context, match data, JIT stack,
//! and output scratch buffers are reused per thread.
use super::ErrKind;
use crate::model::CellText;
use pcre2_sys::*;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};
use std::sync::{Arc, LazyLock, RwLock};

type Compiled = Result<Arc<Pattern>, ErrKind>;
type CacheKey = (String, bool);

const MATCH_LIMIT: u32 = 250_000;
const MULTI_MATCH_FREE_CALLS: u32 = 8;
const MULTI_MATCH_LIMIT: u32 = 50_000;
const SLOW_MULTI_MATCH_LIMIT: u32 = 8_000;
const MULTI_MATCH_SLOW_MS: u64 = 15;
const MULTI_MATCH_TIME_BUDGET_MS: u64 = 100;
const MAX_MULTI_MATCH_CALLS: u32 = 140_000;
const DEPTH_LIMIT: u32 = 1_000;
const HEAP_LIMIT_KIB: u32 = 8 * 1024;
const JIT_STACK_START: usize = 32 * 1024;
const JIT_STACK_MAX: usize = 512 * 1024;
const DEFAULT_OVEC_CAPACITY: u32 = 32;
const MAX_POOLED_OVEC_CAPACITY: u32 = 256;
const MAX_POOLED_OUT_BUF: usize = 64 * 1024;
const MAX_POOLED_HEAPFRAMES: usize = 64 * 1024;
const CALLOUT_STEP_BUDGET: u32 = 2_000_000;
const TLS_PATTERN_CACHE_CAP: usize = 8;

// pcre2-sys binds the match limits and JIT APIs but omits these two public
// 8-bit callout APIs. We only attach a step-budget callout for patterns that
// contain explicit `(?C)` callouts, keeping ordinary patterns free of FFI
// callbacks while preserving cumulative callout budgeting.
#[repr(C)]
struct CalloutBlock {
    _private: [u8; 0],
}

#[repr(C)]
struct CalloutEnumerateBlock {
    _private: [u8; 0],
}

#[repr(C)]
struct SubstituteCalloutBlock {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn pcre2_set_callout_8(
        context: *mut pcre2_match_context_8,
        callback: Option<unsafe extern "C" fn(*mut CalloutBlock, *mut c_void) -> i32>,
        data: *mut c_void,
    ) -> i32;

    fn pcre2_set_substitute_callout_8(
        context: *mut pcre2_match_context_8,
        callback: Option<unsafe extern "C" fn(*mut SubstituteCalloutBlock, *mut c_void) -> i32>,
        data: *mut c_void,
    ) -> i32;

    fn pcre2_callout_enumerate_8(
        code: *const pcre2_code_8,
        callback: unsafe extern "C" fn(*mut CalloutEnumerateBlock, *mut c_void) -> i32,
        data: *mut c_void,
    ) -> i32;
}

unsafe extern "C" fn detect_callout(_: *mut CalloutEnumerateBlock, _: *mut c_void) -> i32 {
    // Non-zero stops enumeration immediately on the first callout item.
    1
}

unsafe extern "C" fn count_step(_: *mut CalloutBlock, data: *mut c_void) -> i32 {
    // The caller lends its budget for the duration of the synchronous C call.
    let budget = unsafe { &mut *data.cast::<u32>() };
    if *budget == 0 {
        return PCRE2_ERROR_CALLOUT;
    }
    *budget -= 1;
    0
}

#[derive(Default)]
struct MultiMatchBudget {
    calls: u32,
    started_at: Option<std::time::Instant>,
    slow: bool,
    limit_modified: bool,
    aborted: bool,
}

impl MultiMatchBudget {
    #[inline]
    fn set_limit(&mut self, context: *mut pcre2_match_context_8, limit: u32) {
        unsafe {
            pcre2_set_match_limit_8(context, limit);
        }
        self.limit_modified = true;
    }

    #[inline]
    fn record_step(&mut self, context: *mut pcre2_match_context_8) -> bool {
        self.calls = self.calls.saturating_add(1);
        if self.calls < MULTI_MATCH_FREE_CALLS {
            return true;
        }
        if self.calls == MULTI_MATCH_FREE_CALLS {
            self.started_at = Some(std::time::Instant::now());
            self.set_limit(context, MULTI_MATCH_LIMIT);
            return true;
        }
        if self.calls > MAX_MULTI_MATCH_CALLS {
            self.aborted = true;
            return false;
        }
        if self.slow || (self.calls & 15) == 0 {
            let elapsed = self
                .started_at
                .expect("multi-match timer initialized at free-call threshold")
                .elapsed();
            if elapsed >= std::time::Duration::from_millis(MULTI_MATCH_TIME_BUDGET_MS) {
                self.aborted = true;
                return false;
            }
            if !self.slow && elapsed >= std::time::Duration::from_millis(MULTI_MATCH_SLOW_MS) {
                self.slow = true;
                self.set_limit(context, SLOW_MULTI_MATCH_LIMIT);
            }
        }
        true
    }
}

struct SubCalloutState<'a> {
    budget: &'a mut MultiMatchBudget,
    context: *mut pcre2_match_context_8,
}

struct SubCalloutGuard {
    context: *mut pcre2_match_context_8,
}

impl Drop for SubCalloutGuard {
    fn drop(&mut self) {
        unsafe {
            pcre2_set_substitute_callout_8(self.context, None, ptr::null_mut());
        }
    }
}

unsafe extern "C" fn count_substitute(_: *mut SubstituteCalloutBlock, data: *mut c_void) -> i32 {
    let state = unsafe { &mut *data.cast::<SubCalloutState<'_>>() };
    if state.budget.record_step(state.context) {
        0
    } else {
        -1
    }
}

static CACHE: LazyLock<RwLock<std::collections::HashMap<CacheKey, Compiled>>> =
    LazyLock::new(|| RwLock::new(std::collections::HashMap::new()));

thread_local! {
    static LAST: RefCell<Vec<(CacheKey, Compiled)>> = const { RefCell::new(Vec::new()) };
    static SCRATCH: RefCell<Option<MatchScratch>> = const { RefCell::new(None) };
}

pub(super) fn compile(pattern: &str, caseless: bool) -> Compiled {
    if pattern.len() > 2048 {
        return Pattern::new(pattern, caseless).map(Arc::new);
    }
    LAST.with(|slot| {
        {
            let mut recent = slot.borrow_mut();
            if let Some(idx) = recent
                .iter()
                .position(|((name, mode), _)| name == pattern && *mode == caseless)
            {
                if idx > 0 {
                    recent.swap(0, idx);
                }
                return recent[0].1.clone();
            }
        }
        let key = (pattern.to_owned(), caseless);
        let cached = CACHE.read().unwrap().get(&key).cloned();
        let compiled = cached.unwrap_or_else(|| {
            let compiled = Pattern::new(pattern, caseless).map(Arc::new);
            let mut map = CACHE.write().unwrap();
            if map.len() >= 256 {
                map.clear();
            }
            map.insert(key.clone(), compiled.clone());
            compiled
        });
        let mut recent = slot.borrow_mut();
        if recent.len() >= TLS_PATTERN_CACHE_CAP {
            recent.pop();
        }
        recent.insert(0, (key, compiled.clone()));
        compiled
    })
}

struct MatchScratch {
    context: NonNull<pcre2_match_context_8>,
    data: NonNull<pcre2_match_data_8>,
    jit_stack: Option<NonNull<pcre2_jit_stack_8>>,
    ovec_capacity: u32,
    out_buf: Vec<u8>,
}

impl MatchScratch {
    fn new(min_ovec: u32) -> Result<Self, ErrKind> {
        let ovec_capacity = min_ovec.max(DEFAULT_OVEC_CAPACITY).min(u16::MAX as u32);
        unsafe {
            let context = NonNull::new(pcre2_match_context_create_8(ptr::null_mut()))
                .ok_or(ErrKind::Value)?;
            let Some(data) = NonNull::new(pcre2_match_data_create_8(ovec_capacity, ptr::null_mut()))
            else {
                pcre2_match_context_free_8(context.as_ptr());
                return Err(ErrKind::Value);
            };
            pcre2_set_match_limit_8(context.as_ptr(), MATCH_LIMIT);
            pcre2_set_depth_limit_8(context.as_ptr(), DEPTH_LIMIT);
            pcre2_set_heap_limit_8(context.as_ptr(), HEAP_LIMIT_KIB);
            let jit_stack =
                NonNull::new(pcre2_jit_stack_create_8(JIT_STACK_START, JIT_STACK_MAX, ptr::null_mut()));
            if let Some(stack) = jit_stack {
                pcre2_jit_stack_assign_8(context.as_ptr(), None, stack.as_ptr().cast());
            }
            Ok(Self {
                context,
                data,
                jit_stack,
                ovec_capacity,
                out_buf: Vec::new(),
            })
        }
    }

    fn ensure_ovec(&mut self, needed: u32) -> Result<(), ErrKind> {
        let needed = needed.max(1).min(u16::MAX as u32);
        if self.ovec_capacity >= needed {
            return Ok(());
        }
        let next = NonNull::new(unsafe { pcre2_match_data_create_8(needed, ptr::null_mut()) })
            .ok_or(ErrKind::Value)?;
        unsafe { pcre2_match_data_free_8(self.data.as_ptr()) };
        self.data = next;
        self.ovec_capacity = needed;
        Ok(())
    }
}

impl Drop for MatchScratch {
    fn drop(&mut self) {
        unsafe {
            // Free match_data and match_context before freeing jit_stack.
            pcre2_match_data_free_8(self.data.as_ptr());
            pcre2_match_context_free_8(self.context.as_ptr());
            if let Some(stack) = self.jit_stack {
                pcre2_jit_stack_free_8(stack.as_ptr());
            }
        }
    }
}

struct ScratchLease {
    scratch: Option<MatchScratch>,
}

impl ScratchLease {
    fn acquire(min_ovec: u32) -> Result<Self, ErrKind> {
        let taken = SCRATCH
            .try_with(|slot| slot.borrow_mut().take())
            .ok()
            .flatten();
        let mut scratch = match taken {
            Some(s) => s,
            None => MatchScratch::new(min_ovec)?,
        };
        if let Err(err) = scratch.ensure_ovec(min_ovec) {
            // Return the still-valid scratch to TLS before propagating the error.
            let _ = SCRATCH.try_with(|slot| {
                let mut guard = slot.borrow_mut();
                if guard.is_none() {
                    *guard = Some(scratch);
                }
            });
            return Err(err);
        }
        Ok(Self {
            scratch: Some(scratch),
        })
    }
}

impl Deref for ScratchLease {
    type Target = MatchScratch;

    fn deref(&self) -> &Self::Target {
        self.scratch.as_ref().expect("scratch lease active")
    }
}

impl DerefMut for ScratchLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.scratch.as_mut().expect("scratch lease active")
    }
}

impl Drop for ScratchLease {
    fn drop(&mut self) {
        let Some(mut scratch) = self.scratch.take() else {
            return;
        };
        let _ = SCRATCH.try_with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard.is_some() {
                return;
            }
            let heapframes =
                unsafe { pcre2_get_match_data_heapframes_size_8(scratch.data.as_ptr()) };
            if scratch.ovec_capacity > MAX_POOLED_OVEC_CAPACITY
                || heapframes > MAX_POOLED_HEAPFRAMES
            {
                // Replace bloated match_data (oversized ovec or interpreter heapframes,
                // which can grow up to HEAP_LIMIT_KIB = 8 MiB) with a fresh small block
                // while keeping the warm match_context and jit_stack.
                let Some(fresh) = NonNull::new(unsafe {
                    pcre2_match_data_create_8(DEFAULT_OVEC_CAPACITY, ptr::null_mut())
                }) else {
                    return;
                };
                unsafe { pcre2_match_data_free_8(scratch.data.as_ptr()) };
                scratch.data = fresh;
                scratch.ovec_capacity = DEFAULT_OVEC_CAPACITY;
            }
            if scratch.out_buf.capacity() > MAX_POOLED_OUT_BUF {
                scratch.out_buf = Vec::new();
            }
            *guard = Some(scratch);
        });
    }
}

pub(super) struct Pattern {
    code: NonNull<pcre2_code_8>,
    capture_count: u32,
    crlf_is_newline: bool,
    has_byte_atom: bool,
    has_callout: bool,
}

// SAFETY: Compiled PCRE2 code (including its JIT executable generated during
// Pattern::new) is immutable after construction. Every matcher exclusively owns
// its leased match_context, match_data, and jit_stack for the duration of matching.
unsafe impl Send for Pattern {}
unsafe impl Sync for Pattern {}

impl Drop for Pattern {
    fn drop(&mut self) {
        unsafe { pcre2_code_free_8(self.code.as_ptr()) }
    }
}

impl Pattern {
    fn new(pattern: &str, caseless: bool) -> Result<Self, ErrKind> {
        let options = PCRE2_UTF | PCRE2_UCP | if caseless { PCRE2_CASELESS } else { 0 };
        let mut error = 0;
        let mut offset = 0;
        // Supply lengths explicitly, including for patterns containing a NUL.
        let code = NonNull::new(unsafe {
            pcre2_compile_8(
                pattern.as_ptr(),
                pattern.len(),
                options,
                &mut error,
                &mut offset,
                ptr::null_mut(),
            )
        })
        .ok_or(ErrKind::Value)?;

        // JIT-compile once while `code` is uniquely owned. Graceful fallback to
        // interpreter if JIT rejects a pattern or is unavailable in the environment.
        let _ = unsafe { pcre2_jit_compile_8(code.as_ptr(), PCRE2_JIT_COMPLETE) };

        let info_u32 = |what| {
            let mut value = 0u32;
            unsafe { pcre2_pattern_info_8(code.as_ptr(), what, (&raw mut value).cast()) };
            value
        };
        let has_callout = unsafe {
            pcre2_callout_enumerate_8(code.as_ptr(), detect_callout, ptr::null_mut()) != 0
        };
        Ok(Self {
            code,
            capture_count: info_u32(PCRE2_INFO_CAPTURECOUNT),
            has_byte_atom: info_u32(PCRE2_INFO_HASBACKSLASHC) != 0,
            crlf_is_newline: matches!(
                info_u32(PCRE2_INFO_NEWLINE),
                PCRE2_NEWLINE_CRLF | PCRE2_NEWLINE_ANY | PCRE2_NEWLINE_ANYCRLF
            ),
            has_callout,
        })
    }

    #[cfg(test)]
    fn jit_size(&self) -> usize {
        let mut size = 0usize;
        unsafe { pcre2_pattern_info_8(self.code.as_ptr(), PCRE2_INFO_JITSIZE, (&raw mut size).cast()) };
        size
    }

    pub(super) fn matches<'a>(&'a self, subject: &'a str) -> Result<Matches<'a>, ErrKind> {
        let needed_ovec = self.capture_count.saturating_add(1).min(u16::MAX as u32);
        let scratch = ScratchLease::acquire(needed_ovec)?;
        Ok(Matches {
            pattern: self,
            subject,
            scratch,
            next_offset: 0,
            retry_empty: false,
            start: 0,
            options: 0,
            populated: 0,
            last_empty: None,
            budget: CALLOUT_STEP_BUDGET,
            multi_budget: MultiMatchBudget::default(),
        })
    }
}

pub(super) struct Matches<'a> {
    pattern: &'a Pattern,
    subject: &'a str,
    scratch: ScratchLease,
    next_offset: usize,
    retry_empty: bool,
    // Save the exact invocation for a substitution using an existing match.
    start: usize,
    options: u32,
    populated: usize,
    last_empty: Option<usize>,
    budget: u32,
    multi_budget: MultiMatchBudget,
}

impl Drop for Matches<'_> {
    fn drop(&mut self) {
        let ctx = self.scratch.context.as_ptr();
        if self.pattern.has_callout {
            // Never leave a stack-local budget pointer inside the pooled match_context.
            unsafe {
                pcre2_set_callout_8(ctx, None, ptr::null_mut());
            }
        }
        if self.multi_budget.limit_modified {
            // Always restore the default per-match limit before returning scratch to TLS.
            unsafe {
                pcre2_set_match_limit_8(ctx, MATCH_LIMIT);
            }
        }
    }
}

impl<'a> Matches<'a> {
    fn attach_budget(&mut self) {
        if !self.pattern.has_callout {
            return;
        }
        // The matcher may move between calls. Refresh the callback pointer
        // after that move and never lend it beyond a synchronous PCRE2 call.
        unsafe {
            pcre2_set_callout_8(
                self.scratch.context.as_ptr(),
                Some(count_step),
                (&raw mut self.budget).cast(),
            );
        }
    }

    pub(super) fn next(&mut self) -> Result<bool, ErrKind> {
        self.attach_budget();
        let ctx_ptr = self.scratch.context.as_ptr();
        loop {
            if !self.multi_budget.record_step(ctx_ptr) {
                return Err(ErrKind::Value);
            }
            self.start = self.next_offset;
            self.options = if self.retry_empty {
                PCRE2_ANCHORED | PCRE2_NOTEMPTY_ATSTART
            } else {
                0
            };
            // Rust strings are valid UTF-8. A byte-oriented \C match can end
            // inside a character: do not pass that offset with NO_UTF_CHECK.
            let tail = self.subject.get(self.start..).ok_or(ErrKind::Value)?;
            self.options |= PCRE2_NO_UTF_CHECK;
            let rc = unsafe {
                pcre2_match_8(
                    self.pattern.code.as_ptr(),
                    self.subject.as_ptr(),
                    self.subject.len(),
                    self.start,
                    self.options,
                    self.scratch.data.as_ptr(),
                    self.scratch.context.as_ptr(),
                )
            };
            if rc > 0 {
                self.populated = rc as usize;
                let (start, end) = self.offsets(0);
                // A pattern using \K may consume input before reporting an
                // empty match. PCRE2 first tries a normal match at that end;
                // if this repeats the empty match, retry anchored/nonempty.
                if start == end && self.last_empty == Some(end) {
                    if self.retry_empty {
                        return Err(ErrKind::Value);
                    }
                    self.retry_empty = true;
                    continue;
                }
                self.next_offset = end;
                self.last_empty = (start == end).then_some(end);
                self.retry_empty = start == end && start == self.start;
                return Ok(true);
            }
            self.populated = 0;
            if rc != PCRE2_ERROR_NOMATCH {
                return Err(ErrKind::Value);
            }
            if !self.retry_empty || tail.is_empty() {
                return Ok(false);
            }
            // Retry the same point anchored/nonempty first. If that fails,
            // PCRE2 advances one Unicode character (or a configured CRLF pair).
            self.next_offset += if self.pattern.crlf_is_newline && tail.starts_with("\r\n") {
                2
            } else {
                tail.chars().next().unwrap().len_utf8()
            };
            self.retry_empty = false;
        }
    }

    pub(super) fn group_count(&self) -> usize {
        (self.pattern.capture_count as usize + 1).min(self.scratch.ovec_capacity as usize)
    }

    fn offsets(&self, group: usize) -> (usize, usize) {
        // Callers checked group < populated, the positive return count of
        // pcre2_match. Each populated group has two initialized offsets.
        debug_assert!(group < self.populated);
        unsafe {
            let pair = pcre2_get_ovector_pointer_8(self.scratch.data.as_ptr()).add(group * 2);
            (*pair, *pair.add(1))
        }
    }

    pub(super) fn group(&self, group: usize) -> Result<&'a str, ErrKind> {
        if group >= self.populated {
            return Ok("");
        }
        let (start, end) = self.offsets(group);
        if start == usize::MAX {
            // PCRE2_UNSET, e.g. an unmatched alternative.
            return Ok("");
        }
        self.subject.get(start..end).ok_or(ErrKind::Value)
    }

    /// Returns `Ok(None)` when zero substitutions were performed (subject unchanged),
    /// or `Ok(Some(text))` containing the substituted string.
    pub(super) fn replace(
        mut self,
        replacement: &str,
        occurrence: i64,
    ) -> Result<Option<CellText>, ErrKind> {
        let mut options = PCRE2_SUBSTITUTE_UNSET_EMPTY
            | PCRE2_SUBSTITUTE_UNKNOWN_UNSET
            | PCRE2_NO_UTF_CHECK;
        if occurrence == 0 {
            // PCRE2 global substitution skips revalidating later UTF offsets.
            // \C may split a multibyte character: validate its match boundaries
            // before handing the global loop to PCRE2 on a Unicode subject.
            if self.pattern.has_byte_atom && !self.subject.is_ascii() {
                while self.next()? {
                    self.group(0)?;
                }
                self.start = 0;
            }
            options |= PCRE2_SUBSTITUTE_GLOBAL;
        } else {
            let mut target = occurrence.unsigned_abs();
            if occurrence < 0 {
                let mut count = 0u64;
                while self.next()? {
                    count += 1;
                }
                if target > count {
                    return Ok(None);
                }
                target = count - target + 1;
                self.next_offset = 0;
                self.retry_empty = false;
                self.last_empty = None;
            }
            for _ in 0..target {
                if !self.next()? {
                    return Ok(None);
                }
            }
            options |= self.options | PCRE2_SUBSTITUTE_MATCHED;
        }
        // One Excel cell fits 32,767 UTF-16 units; at most three UTF-8 bytes
        // per unit plus PCRE2's trailing NUL. Stop on overflow even for "$1$1…".
        const MAX_BUFFER: usize = 32_767 * 3 + 1;
        self.attach_budget();
        let mut capacity = self
            .subject
            .len()
            .saturating_add(replacement.len())
            .saturating_add(16)
            .min(MAX_BUFFER);
        let ctx_ptr = self.scratch.context.as_ptr();
        let data_ptr = self.scratch.data.as_ptr();
        let is_global = (options & PCRE2_SUBSTITUTE_GLOBAL) != 0;
        let mut sub_state = SubCalloutState {
            budget: &mut self.multi_budget,
            context: ctx_ptr,
        };
        let _sub_guard = if is_global {
            unsafe {
                pcre2_set_substitute_callout_8(
                    ctx_ptr,
                    Some(count_substitute),
                    (&raw mut sub_state).cast(),
                );
            }
            Some(SubCalloutGuard { context: ctx_ptr })
        } else {
            None
        };
        loop {
            if self.scratch.out_buf.len() < capacity {
                self.scratch.out_buf.resize(capacity, 0);
            }
            let buf_cap = self.scratch.out_buf.len().min(MAX_BUFFER);
            let mut length = buf_cap;
            let rc = unsafe {
                pcre2_substitute_8(
                    self.pattern.code.as_ptr(),
                    self.subject.as_ptr(),
                    self.subject.len(),
                    self.start,
                    options,
                    data_ptr,
                    ctx_ptr,
                    replacement.as_ptr(),
                    replacement.len(),
                    self.scratch.out_buf.as_mut_ptr(),
                    &mut length,
                )
            };
            if sub_state.budget.aborted {
                return Err(ErrKind::Value);
            }
            if rc == PCRE2_ERROR_NOMEMORY && buf_cap < MAX_BUFFER {
                capacity = MAX_BUFFER;
                continue;
            }
            if rc < 0 {
                return Err(ErrKind::Value);
            }
            if rc == 0 {
                return if self.subject.len() <= 32_767
                    || self.subject.encode_utf16().count() <= 32_767
                {
                    Ok(None)
                } else {
                    Err(ErrKind::Value)
                };
            }
            let result = std::str::from_utf8(&self.scratch.out_buf[..length])
                .map_err(|_| ErrKind::Value)?;
            return if result.len() <= 32_767 || result.encode_utf16().count() <= 32_767 {
                let text = if result.is_empty() {
                    CellText::default()
                } else {
                    CellText::from_interned(result)
                };
                Ok(Some(text))
            } else {
                Err(ErrKind::Value)
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jit_compiles_active_and_reuses_thread_local_scratch_with_reentrancy_and_redos_limits() {
        let pat = compile(r"^INV-(\d{4})-(\d{3})$", false).unwrap();
        assert!(!pat.has_callout);
        assert_eq!(pat.capture_count, 2);
        // On x86_64 Windows/Linux/macOS, pcre2-sys builds with SUPPORT_JIT=1.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert!(pat.jit_size() > 0, "expected PCRE2 JIT machine code to be generated");

        // Verify thread-local scratch pointer reuse across sequential calls.
        let (ctx1, data1) = {
            let mut m = pat.matches("INV-2026-009").unwrap();
            assert!(m.next().unwrap());
            assert_eq!(m.group_count(), 3);
            assert_eq!(m.group(1).unwrap(), "2026");
            assert_eq!(m.group(2).unwrap(), "009");
            (m.scratch.context.as_ptr(), m.scratch.data.as_ptr())
        };
        let (ctx2, data2) = {
            let mut m = pat.matches("INV-2026-010").unwrap();
            assert!(m.next().unwrap());
            assert_eq!(m.group(2).unwrap(), "010");
            (m.scratch.context.as_ptr(), m.scratch.data.as_ptr())
        };
        assert_eq!(ctx1, ctx2, "match_context must be reused from TLS");
        assert_eq!(data1, data2, "match_data must be reused from TLS");

        // Verify re-entrant borrow allocates a distinct fallback without panicking.
        {
            let mut outer = pat.matches("INV-2026-111").unwrap();
            let mut inner = pat.matches("INV-2026-222").unwrap();
            assert_ne!(outer.scratch.context.as_ptr(), inner.scratch.context.as_ptr());
            assert!(outer.next().unwrap());
            assert!(inner.next().unwrap());
            assert_eq!(outer.group(2).unwrap(), "111");
            assert_eq!(inner.group(2).unwrap(), "222");
        }

        // Verify ovec growth for >32 capture groups, then correct group_count for small pattern.
        let many_groups = "(a)".repeat(40);
        let big = compile(&many_groups, false).unwrap();
        let forty_a = "a".repeat(40);
        {
            let mut m = big.matches(&forty_a).unwrap();
            assert!(m.next().unwrap());
            assert_eq!(m.group_count(), 41);
            assert_eq!(m.group(40).unwrap(), "a");
        }
        {
            let mut m = pat.matches("INV-2026-009").unwrap();
            assert!(m.next().unwrap());
            assert_eq!(m.group_count(), 3, "reused larger ovector must still report exact pattern group_count");
        }

        // Verify catastrophic backtracking fails fast with ErrKind::Value under JIT!
        // Include a trailing 'b' after 'x' so PCRE2's required-char start optimization
        // cannot bypass backtracking on `(a+)+b`.
        let redos_cases = [
            (r"(a+)+b", format!("{}xb", "a".repeat(40))),
            (
                r"(*NO_START_OPT)(*NO_AUTO_POSSESS)^(a|aa)+$",
                format!("{}b", "a".repeat(40)),
            ),
        ];
        for (evil, subject) in redos_cases {
            let p = compile(evil, false).unwrap();
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            assert!(
                p.jit_size() > 0,
                "evil pattern {evil} should be JIT-compiled to prove JIT enforces match_limit"
            );
            let res = p.matches(&subject).unwrap().next();
            assert_eq!(res, Err(ErrKind::Value), "ReDoS pattern {evil} must fail with #VALUE!");
        }

        // Verify explicit (?C) callout detection and cleanup on pooled context.
        let with_callout = compile(r"(?=(?:a(?C)){250})", false).unwrap();
        assert!(with_callout.has_callout);
        let long_a = "a".repeat(10_000);
        assert_eq!(
            with_callout.matches(&long_a).unwrap().replace("x", 0),
            Err(ErrKind::Value)
        );
        // Subsequent normal pattern on the same pooled TLS context still works cleanly.
        assert!(pat.matches("INV-2026-999").unwrap().next().unwrap());
    }

    #[test]
    fn multi_match_and_global_substitute_enforce_cumulative_redos_budget_without_hurting_jit() {
        // 1) Adversarial 32k-char global REGEXREPLACE (occurrence = 0) with per-match backtracking
        //    STRICTLY BELOW single-match MATCH_LIMIT (250k): `(?:a|aa){16}b` takes ~131k steps,
        //    so a single match SUCCEEDS, whereas 32k matches without cumulative budgeting would
        //    burn ~4.2 BILLION steps!
        let long_a = "a".repeat(32_000);
        let evil_near_limit =
            compile(r"(*NO_START_OPT)(*NO_AUTO_POSSESS)(?:a|aa){16}b|a", false).unwrap();
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert!(evil_near_limit.jit_size() > 0);
        assert_eq!(
            evil_near_limit.matches(&"a".repeat(40)).unwrap().next(),
            Ok(true),
            "single match of evil_near_limit (~131k steps) must be strictly below 250k MATCH_LIMIT"
        );

        let t0 = std::time::Instant::now();
        let rep_res = evil_near_limit.matches(&long_a).unwrap().replace("x", 0);
        let rep_elapsed = t0.elapsed();
        assert_eq!(
            rep_res,
            Err(ErrKind::Value),
            "adversarial global replace must abort with #VALUE!"
        );
        assert!(
            rep_elapsed < std::time::Duration::from_secs(2),
            "adversarial global replace must terminate rapidly, took {rep_elapsed:?}"
        );

        // 2) Same adversarial pattern under REGEXEXTRACT(..., 1) multi-match loop (`next()`).
        let t1 = std::time::Instant::now();
        let mut ext_m = evil_near_limit.matches(&long_a).unwrap();
        let mut ext_res = Ok(());
        while match ext_m.next() {
            Ok(true) => true,
            Ok(false) => false,
            Err(e) => {
                ext_res = Err(e);
                false
            }
        } {}
        let ext_elapsed = t1.elapsed();
        assert_eq!(
            ext_res,
            Err(ErrKind::Value),
            "adversarial multi-match extract must abort with #VALUE!"
        );
        assert!(
            ext_elapsed < std::time::Duration::from_secs(2),
            "adversarial multi-match extract must terminate rapidly, took {ext_elapsed:?}"
        );

        // 3) Same adversarial pattern under REGEXREPLACE(..., -1) negative occurrence loop.
        let t2 = std::time::Instant::now();
        let neg_res = evil_near_limit.matches(&long_a).unwrap().replace("x", -1);
        let neg_elapsed = t2.elapsed();
        assert_eq!(
            neg_res,
            Err(ErrKind::Value),
            "adversarial negative-occurrence replace must abort with #VALUE!"
        );
        assert!(
            neg_elapsed < std::time::Duration::from_secs(2),
            "adversarial negative-occurrence replace must terminate rapidly, took {neg_elapsed:?}"
        );

        // 4) Moderate per-match backtracking (~32k steps per match, below MULTI_MATCH_LIMIT=50k!)
        //    must still be bounded by the cumulative slow-mode & wall-clock budget.
        let evil_moderate =
            compile(r"(*NO_START_OPT)(*NO_AUTO_POSSESS)(?:a|aa){14}b|a", false).unwrap();
        assert_eq!(
            evil_moderate.matches(&"a".repeat(40)).unwrap().next(),
            Ok(true),
            "single match of evil_moderate (~32k steps) must succeed"
        );
        let t3 = std::time::Instant::now();
        let mod_res = evil_moderate.matches(&long_a).unwrap().replace("x", 0);
        let mod_elapsed = t3.elapsed();
        assert_eq!(
            mod_res,
            Err(ErrKind::Value),
            "moderate per-match ReDoS over 32k chars must hit cumulative budget"
        );
        assert!(
            mod_elapsed < std::time::Duration::from_secs(2),
            "moderate per-match ReDoS must terminate rapidly, took {mod_elapsed:?}"
        );

        // 5) Pooled TLS scratch must restore full MATCH_LIMIT (250k) and detach substitute_callout
        //    after an aborted call! Verify a single match needing ~131k (>50k, <250k) steps still succeeds.
        let single_ok = evil_near_limit.matches(&"a".repeat(40)).unwrap().next();
        assert_eq!(
            single_ok,
            Ok(true),
            "TLS match_limit must be restored to 250k after multi-match budget abort"
        );

        // 6) Legitimate 32k-char global REGEXREPLACE and REGEXEXTRACT must still succeed cleanly
        //    and fast under JIT (no false positives from cumulative budgeting).
        let legit_a = "a".repeat(32_767);
        let simple_a = compile("a", false).unwrap();
        let replaced = simple_a
            .matches(&legit_a)
            .unwrap()
            .replace("b", 0)
            .unwrap()
            .expect("32,767 legitimate replacements must succeed");
        assert_eq!(replaced.len(), 32_767);
        assert!(replaced.bytes().all(|b| b == b'b'));

        let pairs = "12-34,".repeat(5_000);
        let pair_pat = compile(r"(\d+)-(\d+)", false).unwrap();
        let swapped = pair_pat
            .matches(&pairs)
            .unwrap()
            .replace("$2-$1", 0)
            .unwrap()
            .expect("5,000 backreference replacements must succeed");
        assert!(swapped.starts_with("34-12,34-12,"));
        assert_eq!(swapped.len(), pairs.len());

        let mut pair_m = pair_pat.matches(&pairs).unwrap();
        let mut count = 0usize;
        while pair_m.next().unwrap() {
            count += 1;
        }
        assert_eq!(count, 5_000);
    }

    #[test]
    fn interpreter_bloated_heapframes_is_not_pinned_in_tls() {
        // 25 capture groups keeps ovec_capacity == DEFAULT_OVEC_CAPACITY (32 <= 256)
        // while inflating each interpreter heapframe (~528 B) so ~250 nested frames
        // grow match_data->heapframes past MAX_POOLED_HEAPFRAMES (64 KiB) without
        // reaching DEPTH_LIMIT (1_000).
        let pattern_str = format!("(*NO_JIT)(*NO_AUTO_POSSESS)(a)+a{}", "(x)?".repeat(24));
        let interp = compile(&pattern_str, false).unwrap();
        assert_eq!(
            interp.jit_size(),
            0,
            "(*NO_JIT) pattern must run on the PCRE2 interpreter"
        );
        assert!(
            interp.capture_count + 1 <= MAX_POOLED_OVEC_CAPACITY,
            "test must isolate heapframes eviction from ovec_capacity eviction"
        );

        let subject = "a".repeat(251);
        let (ctx_before, bloated_heapframes) = {
            let mut m = interp.matches(&subject).unwrap();
            assert_eq!(m.next(), Ok(true));
            let hf = unsafe { pcre2_get_match_data_heapframes_size_8(m.scratch.data.as_ptr()) };
            (m.scratch.context.as_ptr(), hf)
        };
        assert!(
            bloated_heapframes > MAX_POOLED_HEAPFRAMES,
            "expected interpreter backtracking to grow heapframes > {MAX_POOLED_HEAPFRAMES}, got {bloated_heapframes}"
        );

        // Immediately after ScratchLease::drop, the pooled TLS match_data must not
        // retain the bloated heapframes allocation.
        SCRATCH.with(|slot| {
            let guard = slot.borrow();
            let pooled = guard
                .as_ref()
                .expect("fresh match_data should remain pooled with warm context");
            let pooled_hf =
                unsafe { pcre2_get_match_data_heapframes_size_8(pooled.data.as_ptr()) };
            assert_eq!(
                pooled_hf, 0,
                "bloated heapframes ({bloated_heapframes} B) must not stay pinned in TLS"
            );
            assert_eq!(
                pooled.context.as_ptr(),
                ctx_before,
                "warm match_context should stay pooled after replacing bloated match_data"
            );
        });

        // Subsequent normal call starts with clean match_data (0 heapframes).
        let normal = compile(r"^ok-(\d+)$", false).unwrap();
        {
            let mut m = normal.matches("ok-42").unwrap();
            let hf_before =
                unsafe { pcre2_get_match_data_heapframes_size_8(m.scratch.data.as_ptr()) };
            assert_eq!(
                hf_before, 0,
                "match_data after heapframes eviction must start clean"
            );
            assert_eq!(m.next(), Ok(true));
            assert_eq!(m.group(1), Ok("42"));
        }

        // Small interpreter usage (<= MAX_POOLED_HEAPFRAMES) remains pooled without churn.
        let small_interp = compile("(*NO_JIT)(a)+a", false).unwrap();
        let (small_data, small_hf) = {
            let mut m = small_interp.matches("aaaa").unwrap();
            assert_eq!(m.next(), Ok(true));
            let hf = unsafe { pcre2_get_match_data_heapframes_size_8(m.scratch.data.as_ptr()) };
            (m.scratch.data.as_ptr(), hf)
        };
        assert!(
            small_hf > 0 && small_hf <= MAX_POOLED_HEAPFRAMES,
            "expected small interpreter heapframes in (0, {MAX_POOLED_HEAPFRAMES}], got {small_hf}"
        );
        {
            let m = normal.matches("ok-7").unwrap();
            assert_eq!(
                m.scratch.data.as_ptr(),
                small_data,
                "small interpreter match_data ({small_hf} B) should remain pooled in TLS"
            );
        }
    }
}
