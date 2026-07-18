//! Named-pipe server FFI — the transport under the `pingy-ipc` contracts.
//!
//! Hand-rolled against `libkernel32.a` (ships with the GNU toolchain), same
//! discipline as every other FFI module in this port: no `windows-sys`, no
//! new vendored crates. An accepted pipe instance is handed out as a
//! [`std::fs::File`] — `ReadFile`/`WriteFile` are exactly what `File`'s
//! `Read`/`Write` impls call, so the synchronous `pingy_ipc::frame` helpers
//! work on it unchanged.
//!
//! Client side needs no FFI at all: opening `\\.\pipe\...` with
//! `OpenOptions::new().read(true).write(true)` connects to a waiting
//! instance (that's how the integration tests and, later, the widget do it).

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};

type Handle = isize;

const INVALID_HANDLE_VALUE: Handle = -1;
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
/// Byte-mode both directions — `pingy_ipc::frame` does its own delimiting.
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
/// Client connected between `CreateNamedPipeW` and `ConnectNamedPipe` —
/// success, not an error.
const ERROR_PIPE_CONNECTED: u32 = 535;

const BUFFER_SIZE: u32 = 64 * 1024;

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        lpName: *const u16,
        dwOpenMode: u32,
        dwPipeMode: u32,
        nMaxInstances: u32,
        nOutBufferSize: u32,
        nInBufferSize: u32,
        nDefaultTimeOut: u32,
        lpSecurityAttributes: *mut c_void,
    ) -> Handle;
    fn ConnectNamedPipe(hNamedPipe: Handle, lpOverlapped: *mut c_void) -> i32;
    fn DisconnectNamedPipe(hNamedPipe: Handle) -> i32;
    fn FlushFileBuffers(hFile: Handle) -> i32;
    fn GetLastError() -> u32;
    fn PeekNamedPipe(
        hNamedPipe: Handle,
        lpBuffer: *mut c_void,
        nBufferSize: u32,
        lpBytesRead: *mut u32,
        lpTotalBytesAvail: *mut u32,
        lpBytesLeftThisMessage: *mut u32,
    ) -> i32;
}

/// Bytes waiting to be read, without reading them.
///
/// This is what makes single-threaded full duplex possible on a synchronous
/// pipe: a pending blocking `ReadFile` holds the instance lock and stalls any
/// concurrent `WriteFile` on the same pipe (deadlocking a push-style server),
/// so the per-client loop peeks and only issues a read once bytes are known
/// to be there. Errors (e.g. `ERROR_BROKEN_PIPE`) mean the peer went away.
pub fn bytes_available(pipe: &File) -> io::Result<u32> {
    let mut avail: u32 = 0;
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle() as Handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut avail,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(avail)
}

/// Accept loop for one well-known pipe name. Each [`accept`](Self::accept)
/// creates a fresh instance and blocks until a client connects — the classic
/// one-instance-per-client named-pipe server shape.
pub struct PipeListener {
    name_w: Vec<u16>,
}

impl PipeListener {
    pub fn new(name: &str) -> Self {
        Self {
            name_w: name.encode_utf16().chain(std::iter::once(0)).collect(),
        }
    }

    /// Create the next instance and block until a client connects to it.
    pub fn accept(&self) -> io::Result<File> {
        unsafe {
            let h = CreateNamedPipeW(
                self.name_w.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER_SIZE,
                BUFFER_SIZE,
                0,
                std::ptr::null_mut(),
            );
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // From here the handle is owned by a File, so every early return
            // (and the success path) closes it correctly.
            let file = File::from_raw_handle(h as *mut c_void);
            if ConnectNamedPipe(h, std::ptr::null_mut()) == 0
                && GetLastError() != ERROR_PIPE_CONNECTED
            {
                return Err(io::Error::last_os_error());
            }
            Ok(file)
        }
    }
}

/// Server-side goodbye: push out buffered bytes, then break the connection so
/// the client sees EOF promptly. The `File` drop closes the handle after.
pub fn disconnect(pipe: &File) {
    unsafe {
        let h = pipe.as_raw_handle() as Handle;
        FlushFileBuffers(h);
        DisconnectNamedPipe(h);
    }
}
