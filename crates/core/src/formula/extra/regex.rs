//! Excel's REGEX functions use PCRE2. Only compiled patterns are shared.
//! Match data, limits and allocations belong to an individual evaluation.
use super::ErrKind;
use pcre2_sys::*;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, LazyLock, RwLock};

type Compiled = Result<Arc<Pattern>, ErrKind>;
type CacheKey = (String, bool);

// pcre2-sys binds the match limits but omits this public 8-bit PCRE2 API.
// Built-in match limits restart at each candidate match position. Callouts
// bound backtracking across all positions and all matches in one formula.
#[repr(C)]
struct CalloutBlock {
    _private: [u8; 0],
}
unsafe extern "C" {
    fn pcre2_set_callout_8(
        context: *mut pcre2_match_context_8,
        callback: unsafe extern "C" fn(*mut CalloutBlock, *mut c_void) -> i32,
        data: *mut c_void,
    ) -> i32;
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

static CACHE: LazyLock<RwLock<std::collections::HashMap<CacheKey, Compiled>>> =
    LazyLock::new(|| RwLock::new(std::collections::HashMap::new()));

thread_local! {
    static LAST: std::cell::RefCell<Option<(CacheKey, Compiled)>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn compile(pattern: &str, caseless: bool) -> Compiled {
    if pattern.len() > 2048 {
        return Pattern::new(pattern, caseless).map(Arc::new);
    }
    LAST.with(|slot| {
        if let Some(((name, mode), compiled)) = slot.borrow().as_ref()
            && name == pattern
            && *mode == caseless
        {
            return compiled.clone();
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
        *slot.borrow_mut() = Some((key, compiled.clone()));
        compiled
    })
}

pub(super) struct Pattern {
    code: NonNull<pcre2_code_8>,
    crlf_is_newline: bool,
    has_byte_atom: bool,
}

// SAFETY: Compiled PCRE2 code is immutable after compilation. Every matcher
// exclusively owns its context and match data. We never JIT-compile shared code.
unsafe impl Send for Pattern {}
unsafe impl Sync for Pattern {}

impl Drop for Pattern {
    fn drop(&mut self) {
        unsafe { pcre2_code_free_8(self.code.as_ptr()) }
    }
}

impl Pattern {
    fn new(pattern: &str, caseless: bool) -> Result<Self, ErrKind> {
        let options =
            PCRE2_UTF | PCRE2_UCP | PCRE2_AUTO_CALLOUT | if caseless { PCRE2_CASELESS } else { 0 };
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
        let info = |what| {
            let mut value = 0u32;
            unsafe { pcre2_pattern_info_8(code.as_ptr(), what, (&raw mut value).cast()) };
            value
        };
        Ok(Self {
            code,
            has_byte_atom: info(PCRE2_INFO_HASBACKSLASHC) != 0,
            crlf_is_newline: matches!(
                info(PCRE2_INFO_NEWLINE),
                PCRE2_NEWLINE_CRLF | PCRE2_NEWLINE_ANY | PCRE2_NEWLINE_ANYCRLF
            ),
        })
    }

    pub(super) fn matches<'a>(&'a self, subject: &'a str) -> Result<Matches<'a>, ErrKind> {
        unsafe {
            let context = NonNull::new(pcre2_match_context_create_8(ptr::null_mut()))
                .ok_or(ErrKind::Value)?;
            let Some(data) = NonNull::new(pcre2_match_data_create_from_pattern_8(
                self.code.as_ptr(),
                ptr::null_mut(),
            )) else {
                pcre2_match_context_free_8(context.as_ptr());
                return Err(ErrKind::Value);
            };
            pcre2_set_match_limit_8(context.as_ptr(), 250_000);
            pcre2_set_depth_limit_8(context.as_ptr(), 1_000);
            pcre2_set_heap_limit_8(context.as_ptr(), 8 * 1024); // KiB
            Ok(Matches {
                pattern: self,
                subject,
                context,
                data,
                next_offset: 0,
                retry_empty: false,
                start: 0,
                options: 0,
                populated: 0,
                last_empty: None,
                budget: 2_000_000,
            })
        }
    }
}

pub(super) struct Matches<'a> {
    pattern: &'a Pattern,
    subject: &'a str,
    context: NonNull<pcre2_match_context_8>,
    data: NonNull<pcre2_match_data_8>,
    next_offset: usize,
    retry_empty: bool,
    // Save the exact invocation for a substitution using an existing match.
    start: usize,
    options: u32,
    populated: usize,
    last_empty: Option<usize>,
    budget: u32,
}

impl Drop for Matches<'_> {
    fn drop(&mut self) {
        unsafe {
            pcre2_match_data_free_8(self.data.as_ptr());
            pcre2_match_context_free_8(self.context.as_ptr());
        }
    }
}

impl<'a> Matches<'a> {
    fn attach_budget(&mut self) {
        // The matcher may move between calls. Refresh the callback pointer
        // after that move and never lend it beyond a synchronous PCRE2 call.
        unsafe {
            pcre2_set_callout_8(
                self.context.as_ptr(),
                count_step,
                (&raw mut self.budget).cast(),
            )
        };
    }

    pub(super) fn next(&mut self) -> Result<bool, ErrKind> {
        self.attach_budget();
        loop {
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
                    self.data.as_ptr(),
                    self.context.as_ptr(),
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
        unsafe { pcre2_get_ovector_count_8(self.data.as_ptr()) as usize }
    }

    fn offsets(&self, group: usize) -> (usize, usize) {
        // Callers checked group < populated, the positive return count of
        // pcre2_match. Each populated group has two initialized offsets.
        debug_assert!(group < self.populated);
        unsafe {
            let pair = pcre2_get_ovector_pointer_8(self.data.as_ptr()).add(group * 2);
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

    pub(super) fn replace(mut self, replacement: &str, occurrence: i64) -> Result<String, ErrKind> {
        let mut options = PCRE2_SUBSTITUTE_UNSET_EMPTY | PCRE2_SUBSTITUTE_UNKNOWN_UNSET;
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
                    return Ok(self.subject.to_owned());
                }
                target = count - target + 1;
                self.next_offset = 0;
                self.retry_empty = false;
                self.last_empty = None;
            }
            for _ in 0..target {
                if !self.next()? {
                    return Ok(self.subject.to_owned());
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
        loop {
            let mut out = vec![0u8; capacity];
            let mut length = capacity;
            let rc = unsafe {
                pcre2_substitute_8(
                    self.pattern.code.as_ptr(),
                    self.subject.as_ptr(),
                    self.subject.len(),
                    self.start,
                    options,
                    self.data.as_ptr(),
                    self.context.as_ptr(),
                    replacement.as_ptr(),
                    replacement.len(),
                    out.as_mut_ptr(),
                    &mut length,
                )
            };
            if rc == PCRE2_ERROR_NOMEMORY && capacity < MAX_BUFFER {
                capacity = MAX_BUFFER;
                continue;
            }
            if rc < 0 {
                return Err(ErrKind::Value);
            }
            out.truncate(length);
            let result = String::from_utf8(out).map_err(|_| ErrKind::Value)?;
            return if result.len() <= 32_767 || result.encode_utf16().count() <= 32_767 {
                Ok(result)
            } else {
                Err(ErrKind::Value)
            };
        }
    }
}
