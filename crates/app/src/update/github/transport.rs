//! A request is owned by its worker. WinHTTP callbacks only signal completion;
//! a cancelled operation keeps its I/O buffer until HANDLE_CLOSING.

use super::{BAD_REPLY, Body, Budget, Endpoint, Response, TIMEOUT};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use windows_sys::Win32::{Foundation::GetLastError, Networking::WinHttp::*};

const UNAVAILABLE: &str = "无法连接 GitHub 更新服务，请检查网络后重试";
const CHUNK: usize = super::super::IO_BUF_BYTES;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self, String> {
        if raw.is_null() {
            Err(UNAVAILABLE.into())
        } else {
            Ok(Self(raw))
        }
    }

    fn option(&self, key: u32, value: u32) -> Result<(), String> {
        if unsafe {
            WinHttpSetOption(
                self.0,
                key,
                (&raw const value).cast(),
                size_of::<u32>() as u32,
            )
        } == 0
        {
            return Err(UNAVAILABLE.into());
        }
        Ok(())
    }

    fn header(&self, name: u32) -> Result<Option<String>, String> {
        // WinHttpQueryHeaders takes byte lengths. A successful query excludes
        // the UTF-16 terminator; oversized headers must not be truncated.
        let mut buf = [0u16; 8193];
        let mut len = size_of_val(&buf) as u32;
        if unsafe {
            WinHttpQueryHeaders(
                self.0,
                name,
                null(),
                buf.as_mut_ptr().cast(),
                &mut len,
                null_mut(),
            )
        } == 0
        {
            if unsafe { GetLastError() } == ERROR_WINHTTP_HEADER_NOT_FOUND {
                return Ok(None);
            }
            return Err(BAD_REPLY.into());
        }
        let n = len as usize / 2;
        if len % 2 != 0 || n >= buf.len() || buf[..n].contains(&0) {
            return Err(BAD_REPLY.into());
        }
        String::from_utf16(&buf[..n])
            .map(Some)
            .map_err(|_| BAD_REPLY.into())
    }
}

struct Context {
    complete: mpsc::Sender<(u32, u32)>,
    buffer: Vec<u8>,
}

unsafe extern "system" fn callback(
    _: *mut c_void,
    context: usize,
    status: u32,
    _: *mut c_void,
    size: u32,
) {
    let ctx = context as *mut Context;
    if ctx.is_null() {
        return;
    }
    if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // WinHTTP guarantees no other callback for this request can be in
        // progress at this point. The last notification owns the allocation.
        unsafe { drop(Box::from_raw(ctx)) };
    } else {
        let _ = unsafe { &(*ctx).complete }.send((status, size));
    }
}

pub(super) struct Stream {
    // Drop in child-to-parent order. Closing the request cancels pending I/O.
    request: Handle,
    _connection: Handle,
    _session: Handle,
    events: Receiver<(u32, u32)>,
    buffer: *mut u8,
}

impl Stream {
    fn wait(&self, ok: i32, expected: u32, budget: &Budget) -> Result<usize, String> {
        if ok == 0 {
            return Err(UNAVAILABLE.into());
        }
        let end = budget
            .end
            .min(Instant::now() + super::super::DOWNLOAD_STALL);
        loop {
            budget.remaining()?;
            let remaining = end.checked_duration_since(Instant::now()).ok_or(TIMEOUT)?;
            match self
                .events
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Ok((status, n)) if status == expected => return Ok(n as usize),
                Err(RecvTimeoutError::Timeout) => {}
                _ => return Err(UNAVAILABLE.into()),
            }
        }
    }
}

impl Body for Stream {
    fn read(&mut self, max: usize, budget: &Budget) -> Result<&[u8], String> {
        budget.remaining()?;
        let want = max.min(CHUNK);
        let ok =
            unsafe { WinHttpReadData(self.request.0, self.buffer.cast(), want as u32, null_mut()) };
        let n = self.wait(ok, WINHTTP_CALLBACK_STATUS_READ_COMPLETE, budget)?;
        if n > want {
            return Err(BAD_REPLY.into());
        }
        // Read completion synchronizes the buffer. The mutable borrow forbids
        // another read or close until this view is dropped.
        Ok(unsafe { std::slice::from_raw_parts(self.buffer, n) })
    }
}

pub(super) fn open(
    target: &Endpoint,
    peek: bool,
    budget: &Budget,
) -> Result<Response<Stream>, String> {
    let session = Handle::new(unsafe {
        WinHttpOpen(
            wide("CELLAN-Updater/1").as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            null(),
            null(),
            WINHTTP_FLAG_ASYNC,
        )
    })?;
    let connect = if budget.cancel.is_none() { 3000 } else { 8000 };
    if unsafe { WinHttpSetTimeouts(session.0, connect, connect, connect, 30_000) } == 0 {
        return Err(UNAVAILABLE.into());
    }
    let connection =
        Handle::new(unsafe { WinHttpConnect(session.0, wide(target.host).as_ptr(), 443, 0) })?;
    let request = Handle::new(unsafe {
        WinHttpOpenRequest(
            connection.0,
            wide("GET").as_ptr(),
            wide(&target.path).as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH | WINHTTP_FLAG_ESCAPE_DISABLE_QUERY,
        )
    })?;
    request.option(
        WINHTTP_OPTION_DISABLE_FEATURE,
        WINHTTP_DISABLE_REDIRECTS
            | WINHTTP_DISABLE_AUTHENTICATION
            | WINHTTP_DISABLE_COOKIES
            | WINHTTP_DISABLE_KEEP_ALIVE,
    )?;
    request.option(
        WINHTTP_OPTION_AUTOLOGON_POLICY,
        WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
    )?;
    request.option(WINHTTP_OPTION_MAX_RESPONSE_HEADER_SIZE, 32 * 1024)?;
    let headers = if peek {
        "Accept-Encoding: identity\r\nRange: bytes=0-1\r\n"
    } else {
        "Accept-Encoding: identity\r\n"
    };
    if unsafe {
        WinHttpAddRequestHeaders(
            request.0,
            wide(headers).as_ptr(),
            u32::MAX,
            WINHTTP_ADDREQ_FLAG_ADD,
        )
    } == 0
    {
        return Err(UNAVAILABLE.into());
    }

    let (complete, events) = mpsc::channel();
    let mut state = Box::new(Context {
        complete,
        buffer: vec![0; CHUNK],
    });
    let buffer = state.buffer.as_mut_ptr();
    let context = Box::into_raw(state) as usize;
    let flags = WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
        | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE
        | WINHTTP_CALLBACK_STATUS_READ_COMPLETE
        | WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
        | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;
    if unsafe {
        WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_CONTEXT_VALUE,
            (&raw const context).cast(),
            size_of::<usize>() as u32,
        ) == 0
            || WinHttpSetStatusCallback(request.0, Some(callback), flags, 0)
                .is_some_and(|p| p as usize == usize::MAX)
    } {
        // No callback was registered and no operation has started.
        unsafe { drop(Box::from_raw(context as *mut Context)) };
        return Err(UNAVAILABLE.into());
    }
    let body = Stream {
        request,
        _connection: connection,
        _session: session,
        events,
        buffer,
    };
    let req = &body.request;
    budget.remaining()?;
    let sent = unsafe { WinHttpSendRequest(req.0, null(), 0, null(), 0, 0, context) };
    body.wait(sent, WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE, budget)?;
    budget.remaining()?;
    let received = unsafe { WinHttpReceiveResponse(req.0, null_mut()) };
    body.wait(received, WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE, budget)?;
    let status = req
        .header(WINHTTP_QUERY_STATUS_CODE)?
        .ok_or(BAD_REPLY)?
        .parse::<u16>()
        .map_err(|_| BAD_REPLY)?;
    if super::super::is_redirect_status(status) {
        let location = req.header(WINHTTP_QUERY_LOCATION)?;
        return Ok(Response {
            status,
            location,
            length: None,
            range: None,
            body,
        });
    }
    if req
        .header(WINHTTP_QUERY_CONTENT_ENCODING)?
        .is_some_and(|s| !s.eq_ignore_ascii_case("identity"))
    {
        return Err(BAD_REPLY.into());
    }
    let length = req
        .header(WINHTTP_QUERY_CONTENT_LENGTH)?
        .map(|s| s.parse::<u64>())
        .transpose()
        .map_err(|_| BAD_REPLY)?;
    let range = req.header(WINHTTP_QUERY_CONTENT_RANGE)?;
    Ok(Response {
        status,
        location: None,
        length,
        range,
        body,
    })
}
