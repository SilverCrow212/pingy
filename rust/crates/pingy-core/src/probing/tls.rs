//! Client-side TLS over a `TcpStream` via **schannel** (SSPI) — the HTTPS
//! half of the service check.
//!
//! Hand-rolled `secur32.dll` FFI, same rationale as `probing::icmp` and
//! `util::local_host`: current windows-* crates need `dlltool` on
//! windows-gnu, while `libsecur32.a` ships with the Rust GNU toolchain.
//! Zero new vendored dependencies (air-gap, plan §5). Schannel is also what
//! .NET's `SslStream` wraps, so certificate trust decisions come from the
//! same Windows store the C# client consulted.
//!
//! Parity notes vs C# `HttpServiceCheck`:
//! - Strict mode lets schannel auto-validate the chain + hostname
//!   (`SCH_CRED_AUTO_CRED_VALIDATION`); validation failures surface as
//!   `TlsError::CertInvalid` — the C# `AuthenticationException` → "CertInvalid"
//!   path. No revocation fetch (SocketsHttpHandler default
//!   `CheckCertificateRevocationList = false`).
//! - `accept_self_signed` maps to `SCH_CRED_MANUAL_CRED_VALIDATION` and then
//!   validates nothing — the C# `RemoteCertificateValidationCallback = true`.
//! - One overall deadline: every internal socket read/write re-arms the
//!   socket timeout with the remaining budget first.
//!
//! Scope: exactly what a one-shot `GET` needs. No client certificates
//! (`SEC_I_INCOMPLETE_CREDENTIALS` fails the check), no graceful TLS
//! shutdown (the check closes the connection anyway). Post-handshake
//! messages (TLS 1.3 session tickets / renegotiation) are handled by
//! re-driving the handshake loop.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Instant;

// --- Win32 FFI (secur32.dll) -------------------------------------------------

/// `SecHandle` — doubles as `CredHandle` and `CtxtHandle`.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SecHandle {
    dw_lower: usize,
    dw_upper: usize,
}

#[repr(C)]
struct SecBuffer {
    cb_buffer: u32,
    buffer_type: u32,
    pv_buffer: *mut core::ffi::c_void,
}

#[repr(C)]
struct SecBufferDesc {
    ul_version: u32,
    c_buffers: u32,
    p_buffers: *mut SecBuffer,
}

/// `SCHANNEL_CRED` (version 4 — the pre-Win11 shape, still accepted
/// everywhere; `SCH_CREDENTIALS` v5 adds nothing this probe needs).
#[repr(C)]
struct SchannelCred {
    dw_version: u32,
    c_creds: u32,
    pa_cred: *const core::ffi::c_void,
    h_root_store: *const core::ffi::c_void,
    c_mappers: u32,
    aph_mappers: *const core::ffi::c_void,
    c_supported_algs: u32,
    palg_supported_algs: *const core::ffi::c_void,
    grbit_enabled_protocols: u32,
    dw_minimum_cipher_strength: u32,
    dw_maximum_cipher_strength: u32,
    dw_session_lifespan: u32,
    dw_flags: u32,
    dw_cred_format: u32,
}

/// `SecPkgContext_StreamSizes`.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct StreamSizes {
    cb_header: u32,
    cb_trailer: u32,
    cb_maximum_message: u32,
    c_buffers: u32,
    cb_block_size: u32,
}

#[link(name = "secur32")]
extern "system" {
    #[allow(clippy::too_many_arguments)]
    fn AcquireCredentialsHandleW(
        psz_principal: *const u16,
        psz_package: *const u16,
        f_credential_use: u32,
        pv_logon_id: *const core::ffi::c_void,
        p_auth_data: *const core::ffi::c_void,
        p_get_key_fn: *const core::ffi::c_void,
        pv_get_key_argument: *const core::ffi::c_void,
        ph_credential: *mut SecHandle,
        pts_expiry: *mut i64,
    ) -> i32;
    fn FreeCredentialsHandle(ph_credential: *mut SecHandle) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn InitializeSecurityContextW(
        ph_credential: *mut SecHandle,
        ph_context: *mut SecHandle,
        psz_target_name: *const u16,
        f_context_req: u32,
        reserved1: u32,
        target_data_rep: u32,
        p_input: *const SecBufferDesc,
        reserved2: u32,
        ph_new_context: *mut SecHandle,
        p_output: *mut SecBufferDesc,
        pf_context_attr: *mut u32,
        pts_expiry: *mut i64,
    ) -> i32;
    fn DeleteSecurityContext(ph_context: *mut SecHandle) -> i32;
    fn QueryContextAttributesW(
        ph_context: *mut SecHandle,
        ul_attribute: u32,
        p_buffer: *mut core::ffi::c_void,
    ) -> i32;
    fn EncryptMessage(
        ph_context: *mut SecHandle,
        f_qop: u32,
        p_message: *mut SecBufferDesc,
        message_seq_no: u32,
    ) -> i32;
    fn DecryptMessage(
        ph_context: *mut SecHandle,
        p_message: *mut SecBufferDesc,
        message_seq_no: u32,
        pf_qop: *mut u32,
    ) -> i32;
    fn FreeContextBuffer(pv_context_buffer: *mut core::ffi::c_void) -> i32;
}

const SECPKG_CRED_OUTBOUND: u32 = 2;
const SECBUFFER_VERSION: u32 = 0;
const SECBUFFER_EMPTY: u32 = 0;
const SECBUFFER_DATA: u32 = 1;
const SECBUFFER_TOKEN: u32 = 2;
const SECBUFFER_EXTRA: u32 = 5;
const SECBUFFER_STREAM_TRAILER: u32 = 6;
const SECBUFFER_STREAM_HEADER: u32 = 7;
const SECPKG_ATTR_STREAM_SIZES: u32 = 4;

const SCHANNEL_CRED_VERSION: u32 = 4;
const SCH_CRED_NO_SERVERNAME_CHECK: u32 = 0x4;
const SCH_CRED_MANUAL_CRED_VALIDATION: u32 = 0x8;
const SCH_CRED_NO_DEFAULT_CREDS: u32 = 0x10;
const SCH_CRED_AUTO_CRED_VALIDATION: u32 = 0x20;

const ISC_REQ_REPLAY_DETECT: u32 = 0x4;
const ISC_REQ_SEQUENCE_DETECT: u32 = 0x8;
const ISC_REQ_CONFIDENTIALITY: u32 = 0x10;
const ISC_REQ_ALLOCATE_MEMORY: u32 = 0x100;
const ISC_REQ_STREAM: u32 = 0x8000;
const ISC_FLAGS: u32 = ISC_REQ_REPLAY_DETECT
    | ISC_REQ_SEQUENCE_DETECT
    | ISC_REQ_CONFIDENTIALITY
    | ISC_REQ_ALLOCATE_MEMORY
    | ISC_REQ_STREAM;

const SEC_E_OK: i32 = 0;
const SEC_I_CONTINUE_NEEDED: i32 = 0x0009_0312;
const SEC_I_CONTEXT_EXPIRED: i32 = 0x0009_0317;
const SEC_E_INCOMPLETE_MESSAGE: i32 = 0x8009_0318_u32 as i32;
const SEC_I_INCOMPLETE_CREDENTIALS: i32 = 0x0009_0320;
const SEC_I_RENEGOTIATE: i32 = 0x0009_0321;

/// Statuses that mean "the server certificate failed validation" — the C#
/// `AuthenticationException` bucket. Schannel usually reports the SEC_E_*
/// form but can forward CERT_E_*/CRYPT_E_* from the chain engine.
const CERT_FAILURES: [i32; 8] = [
    0x8009_0322_u32 as i32, // SEC_E_WRONG_PRINCIPAL
    0x8009_0325_u32 as i32, // SEC_E_UNTRUSTED_ROOT
    0x8009_0327_u32 as i32, // SEC_E_CERT_UNKNOWN
    0x8009_0328_u32 as i32, // SEC_E_CERT_EXPIRED
    0x800B_0101_u32 as i32, // CERT_E_EXPIRED
    0x800B_0109_u32 as i32, // CERT_E_UNTRUSTEDROOT
    0x800B_010F_u32 as i32, // CERT_E_CN_NO_MATCH
    0x8009_2010_u32 as i32, // CRYPT_E_REVOKED
];

// `UNISP_NAME` — selects the schannel SSP.
const UNISP_NAME: &str = "Microsoft Unified Security Protocol Provider";

// --- Errors -------------------------------------------------------------------

/// Handshake outcome the service check can map straight onto its status
/// vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsError {
    /// Server certificate failed validation ("CertInvalid").
    CertInvalid,
    /// The overall deadline expired ("Timeout").
    Timeout,
    /// Anything else — protocol failure, connection drop ("HttpError").
    Failed,
}

// --- RAII guards ----------------------------------------------------------------

struct CredGuard(SecHandle);

impl Drop for CredGuard {
    fn drop(&mut self) {
        // SAFETY: handle came from AcquireCredentialsHandleW, freed once.
        unsafe { FreeCredentialsHandle(&mut self.0) };
    }
}

struct CtxtGuard(SecHandle);

impl Drop for CtxtGuard {
    fn drop(&mut self) {
        // SAFETY: handle came from InitializeSecurityContextW, deleted once.
        unsafe { DeleteSecurityContext(&mut self.0) };
    }
}

/// Output token allocated by schannel (`ISC_REQ_ALLOCATE_MEMORY`); freed with
/// `FreeContextBuffer` on every path.
struct OutToken(SecBuffer);

impl OutToken {
    fn bytes(&self) -> &[u8] {
        if self.0.pv_buffer.is_null() || self.0.cb_buffer == 0 {
            return &[];
        }
        // SAFETY: schannel filled cb_buffer bytes at pv_buffer.
        unsafe {
            std::slice::from_raw_parts(self.0.pv_buffer as *const u8, self.0.cb_buffer as usize)
        }
    }
}

impl Drop for OutToken {
    fn drop(&mut self) {
        if !self.0.pv_buffer.is_null() {
            // SAFETY: buffer was allocated by the SSP for us.
            unsafe { FreeContextBuffer(self.0.pv_buffer) };
        }
    }
}

// --- TlsStream ------------------------------------------------------------------

/// An established client TLS session over a `TcpStream`. Reads and writes
/// respect the single `deadline` fixed at connect time.
pub struct TlsStream {
    stream: TcpStream,
    ctx: CtxtGuard,
    _cred: CredGuard,
    sizes: StreamSizes,
    target: Vec<u16>,
    deadline: Instant,
    /// Ciphertext received but not yet decrypted.
    enc: Vec<u8>,
    /// Plaintext decrypted but not yet handed to the caller.
    plain: Vec<u8>,
    eof: bool,
}

impl TlsStream {
    /// Run the client handshake for `server_name` on an already-connected
    /// stream. All socket I/O finishes before `deadline` or fails.
    pub fn connect(
        stream: TcpStream,
        server_name: &str,
        accept_self_signed: bool,
        deadline: Instant,
    ) -> Result<Self, TlsError> {
        let mut cred = acquire_credentials(accept_self_signed)?;
        let target = wide(server_name);

        // Initial call: no input yet; schannel hands back the ClientHello.
        let mut ctx_handle = SecHandle::default();
        let mut out = SecBuffer {
            cb_buffer: 0,
            buffer_type: SECBUFFER_TOKEN,
            pv_buffer: std::ptr::null_mut(),
        };
        let mut out_desc = SecBufferDesc {
            ul_version: SECBUFFER_VERSION,
            c_buffers: 1,
            p_buffers: &mut out,
        };
        let mut attrs = 0u32;
        // SAFETY: cred is live; ctx_handle/out_desc/attrs outlive the call;
        // a null p_input is the documented first-call form.
        let status = unsafe {
            InitializeSecurityContextW(
                &mut cred.0,
                std::ptr::null_mut(),
                target.as_ptr(),
                ISC_FLAGS,
                0,
                0,
                std::ptr::null(),
                0,
                &mut ctx_handle,
                &mut out_desc,
                &mut attrs,
                std::ptr::null_mut(),
            )
        };
        let token = OutToken(out);
        if status != SEC_I_CONTINUE_NEEDED {
            return Err(map_handshake_error(status));
        }
        let ctx = CtxtGuard(ctx_handle);

        let mut tls = Self {
            stream,
            ctx,
            _cred: cred,
            sizes: StreamSizes::default(),
            target,
            deadline,
            enc: Vec::new(),
            plain: Vec::new(),
            eof: false,
        };

        tls.send_raw(token.bytes()).map_err(io_to_tls)?;
        drop(token);

        let leftover = tls.drive_handshake(Vec::new())?;
        tls.enc = leftover;

        // SAFETY: ctx is an established context; StreamSizes matches the
        // SECPKG_ATTR_STREAM_SIZES output shape.
        let ok = unsafe {
            QueryContextAttributesW(
                &mut tls.ctx.0,
                SECPKG_ATTR_STREAM_SIZES,
                &mut tls.sizes as *mut _ as *mut core::ffi::c_void,
            )
        };
        if ok != SEC_E_OK {
            return Err(TlsError::Failed);
        }
        Ok(tls)
    }

    /// The underlying socket (for peer-addr style introspection).
    pub fn get_ref(&self) -> &TcpStream {
        &self.stream
    }

    /// Exchange handshake tokens until schannel reports the session is
    /// established. `input` seeds the loop (empty on connect; the leftover
    /// token bytes on a post-handshake `SEC_I_RENEGOTIATE`). Returns any
    /// trailing ciphertext that arrived behind the final handshake record.
    fn drive_handshake(&mut self, input: Vec<u8>) -> Result<Vec<u8>, TlsError> {
        let mut in_buf = input;
        loop {
            if in_buf.is_empty() {
                self.recv_into(&mut in_buf).map_err(io_to_tls)?;
            }

            let mut in_bufs = [
                SecBuffer {
                    cb_buffer: in_buf.len() as u32,
                    buffer_type: SECBUFFER_TOKEN,
                    pv_buffer: in_buf.as_mut_ptr() as *mut core::ffi::c_void,
                },
                SecBuffer {
                    cb_buffer: 0,
                    buffer_type: SECBUFFER_EMPTY,
                    pv_buffer: std::ptr::null_mut(),
                },
            ];
            let in_desc = SecBufferDesc {
                ul_version: SECBUFFER_VERSION,
                c_buffers: 2,
                p_buffers: in_bufs.as_mut_ptr(),
            };
            let mut out = SecBuffer {
                cb_buffer: 0,
                buffer_type: SECBUFFER_TOKEN,
                pv_buffer: std::ptr::null_mut(),
            };
            let mut out_desc = SecBufferDesc {
                ul_version: SECBUFFER_VERSION,
                c_buffers: 1,
                p_buffers: &mut out,
            };
            let mut attrs = 0u32;
            let cred_ptr: *mut SecHandle = &mut self._cred.0;
            let ctx_ptr: *mut SecHandle = &mut self.ctx.0;
            // SAFETY: context is live; in_buf backs the input buffers and
            // outlives the call; output is SSP-allocated (freed via OutToken).
            // ctx_ptr doubles as phContext and phNewContext — the documented
            // continue-handshake form.
            let status = unsafe {
                InitializeSecurityContextW(
                    cred_ptr,
                    ctx_ptr,
                    self.target.as_ptr(),
                    ISC_FLAGS,
                    0,
                    0,
                    &in_desc,
                    0,
                    ctx_ptr,
                    &mut out_desc,
                    &mut attrs,
                    std::ptr::null_mut(),
                )
            };
            let token = OutToken(out);

            if status == SEC_E_INCOMPLETE_MESSAGE {
                // Partial TLS record — pull more bytes and retry as-is.
                self.recv_into(&mut in_buf).map_err(io_to_tls)?;
                continue;
            }

            if !token.bytes().is_empty() {
                self.send_raw(token.bytes()).map_err(io_to_tls)?;
            }

            // Unconsumed trailing bytes live at the end of in_buf.
            let extra = if in_bufs[1].buffer_type == SECBUFFER_EXTRA {
                let cb = in_bufs[1].cb_buffer as usize;
                in_buf[in_buf.len() - cb..].to_vec()
            } else {
                Vec::new()
            };

            match status {
                SEC_E_OK => return Ok(extra),
                SEC_I_CONTINUE_NEEDED => in_buf = extra,
                SEC_I_INCOMPLETE_CREDENTIALS => return Err(TlsError::Failed), // wants a client cert
                other => return Err(map_handshake_error(other)),
            }
        }
    }

    /// Decrypt whatever complete records sit in `self.enc`, appending
    /// plaintext to `self.plain`. Returns false when more ciphertext is
    /// needed first.
    fn decrypt_pending(&mut self) -> io::Result<bool> {
        let mut bufs = [
            SecBuffer {
                cb_buffer: self.enc.len() as u32,
                buffer_type: SECBUFFER_DATA,
                pv_buffer: self.enc.as_mut_ptr() as *mut core::ffi::c_void,
            },
            SecBuffer {
                cb_buffer: 0,
                buffer_type: SECBUFFER_EMPTY,
                pv_buffer: std::ptr::null_mut(),
            },
            SecBuffer {
                cb_buffer: 0,
                buffer_type: SECBUFFER_EMPTY,
                pv_buffer: std::ptr::null_mut(),
            },
            SecBuffer {
                cb_buffer: 0,
                buffer_type: SECBUFFER_EMPTY,
                pv_buffer: std::ptr::null_mut(),
            },
        ];
        let mut desc = SecBufferDesc {
            ul_version: SECBUFFER_VERSION,
            c_buffers: 4,
            p_buffers: bufs.as_mut_ptr(),
        };
        // SAFETY: context is live; enc backs the DATA buffer and outlives the
        // call (DecryptMessage decrypts in place).
        let status = unsafe { DecryptMessage(&mut self.ctx.0, &mut desc, 0, std::ptr::null_mut()) };

        match status {
            SEC_E_OK | SEC_I_RENEGOTIATE => {
                for b in &bufs {
                    if b.buffer_type == SECBUFFER_DATA && b.cb_buffer > 0 && !b.pv_buffer.is_null()
                    {
                        // SAFETY: DATA points into enc, which is still alive.
                        let data = unsafe {
                            std::slice::from_raw_parts(
                                b.pv_buffer as *const u8,
                                b.cb_buffer as usize,
                            )
                        };
                        self.plain.extend_from_slice(data);
                    }
                }
                let extra = bufs
                    .iter()
                    .find(|b| b.buffer_type == SECBUFFER_EXTRA && b.cb_buffer > 0)
                    .map(|b| self.enc[self.enc.len() - b.cb_buffer as usize..].to_vec())
                    .unwrap_or_default();

                if status == SEC_I_RENEGOTIATE {
                    // TLS 1.3 session tickets / renegotiation: the token is in
                    // the extra bytes — re-drive the handshake with it.
                    let leftover = self
                        .drive_handshake(extra)
                        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "renegotiate"))?;
                    self.enc = leftover;
                } else {
                    self.enc = extra;
                }
                Ok(true)
            }
            SEC_E_INCOMPLETE_MESSAGE => Ok(false),
            SEC_I_CONTEXT_EXPIRED => {
                // Orderly TLS shutdown from the peer.
                self.eof = true;
                self.enc.clear();
                Ok(true)
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "DecryptMessage")),
        }
    }

    /// Arm the socket timeouts with the remaining budget, then write.
    fn send_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        arm_deadline(&self.stream, self.deadline)?;
        self.stream.write_all(bytes)
    }

    /// Arm the socket timeouts, then append one read's worth of bytes.
    /// EOF mid-handshake is an error (the peer hung up on us).
    fn recv_into(&mut self, buf: &mut Vec<u8>) -> io::Result<()> {
        arm_deadline(&self.stream, self.deadline)?;
        let mut chunk = [0u8; 4096];
        let n = self.stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.plain.is_empty() {
                let n = buf.len().min(self.plain.len());
                buf[..n].copy_from_slice(&self.plain[..n]);
                self.plain.drain(..n);
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            if !self.enc.is_empty() && self.decrypt_pending()? {
                continue;
            }
            // Need more ciphertext. A raw-TCP close without a TLS shutdown is
            // common for "Connection: close" responses — treat as EOF, like
            // the plain-HTTP path treats read()==0.
            arm_deadline(&self.stream, self.deadline)?;
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk)? {
                0 => {
                    self.eof = true;
                    return Ok(0);
                }
                n => self.enc.extend_from_slice(&chunk[..n]),
            }
        }
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk = buf.len().min(self.sizes.cb_maximum_message as usize);
        let header = self.sizes.cb_header as usize;
        let trailer = self.sizes.cb_trailer as usize;

        let mut msg = vec![0u8; header + chunk + trailer];
        msg[header..header + chunk].copy_from_slice(&buf[..chunk]);

        let mut bufs = [
            SecBuffer {
                cb_buffer: header as u32,
                buffer_type: SECBUFFER_STREAM_HEADER,
                pv_buffer: msg.as_mut_ptr() as *mut core::ffi::c_void,
            },
            SecBuffer {
                cb_buffer: chunk as u32,
                buffer_type: SECBUFFER_DATA,
                pv_buffer: unsafe { msg.as_mut_ptr().add(header) } as *mut core::ffi::c_void,
            },
            SecBuffer {
                cb_buffer: trailer as u32,
                buffer_type: SECBUFFER_STREAM_TRAILER,
                pv_buffer: unsafe { msg.as_mut_ptr().add(header + chunk) }
                    as *mut core::ffi::c_void,
            },
            SecBuffer {
                cb_buffer: 0,
                buffer_type: SECBUFFER_EMPTY,
                pv_buffer: std::ptr::null_mut(),
            },
        ];
        let mut desc = SecBufferDesc {
            ul_version: SECBUFFER_VERSION,
            c_buffers: 4,
            p_buffers: bufs.as_mut_ptr(),
        };
        // SAFETY: context is live; all buffers point into msg, which outlives
        // the call (EncryptMessage encrypts in place).
        let status = unsafe { EncryptMessage(&mut self.ctx.0, 0, &mut desc, 0) };
        if status != SEC_E_OK {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "EncryptMessage"));
        }

        // The trailer may shrink; send exactly what schannel produced.
        let total = (bufs[0].cb_buffer + bufs[1].cb_buffer + bufs[2].cb_buffer) as usize;
        self.send_raw(&msg[..total])?;
        Ok(chunk)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

// --- Helpers --------------------------------------------------------------------

fn acquire_credentials(accept_self_signed: bool) -> Result<CredGuard, TlsError> {
    let flags = SCH_CRED_NO_DEFAULT_CREDS
        | if accept_self_signed {
            SCH_CRED_MANUAL_CRED_VALIDATION | SCH_CRED_NO_SERVERNAME_CHECK
        } else {
            SCH_CRED_AUTO_CRED_VALIDATION
        };

    let cred_cfg = SchannelCred {
        dw_version: SCHANNEL_CRED_VERSION,
        c_creds: 0,
        pa_cred: std::ptr::null(),
        h_root_store: std::ptr::null(),
        c_mappers: 0,
        aph_mappers: std::ptr::null(),
        c_supported_algs: 0,
        palg_supported_algs: std::ptr::null(),
        grbit_enabled_protocols: 0, // system defaults
        dw_minimum_cipher_strength: 0,
        dw_maximum_cipher_strength: 0,
        dw_session_lifespan: 0,
        dw_flags: flags,
        dw_cred_format: 0,
    };

    let package = wide(UNISP_NAME);
    let mut handle = SecHandle::default();
    let mut expiry = 0i64;
    // SAFETY: package is NUL-terminated; cred_cfg outlives the call; handle
    // and expiry are plain out-params.
    let status = unsafe {
        AcquireCredentialsHandleW(
            std::ptr::null(),
            package.as_ptr(),
            SECPKG_CRED_OUTBOUND,
            std::ptr::null(),
            &cred_cfg as *const _ as *const core::ffi::c_void,
            std::ptr::null(),
            std::ptr::null(),
            &mut handle,
            &mut expiry,
        )
    };
    if status != SEC_E_OK {
        return Err(TlsError::Failed);
    }
    Ok(CredGuard(handle))
}

fn map_handshake_error(status: i32) -> TlsError {
    if CERT_FAILURES.contains(&status) {
        TlsError::CertInvalid
    } else {
        TlsError::Failed
    }
}

fn io_to_tls(e: io::Error) -> TlsError {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => TlsError::Timeout,
        _ => TlsError::Failed,
    }
}

/// Remaining budget → socket read/write timeouts; expired → `TimedOut`.
fn arm_deadline(stream: &TcpStream, deadline: Instant) -> io::Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline"));
    }
    stream.set_read_timeout(Some(left))?;
    stream.set_write_timeout(Some(left))
}

/// NUL-terminated UTF-16.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_struct_layouts_match_the_x64_headers() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<SecHandle>(), 16);
        assert_eq!(size_of::<SecBuffer>(), 16);
        assert_eq!(offset_of!(SecBuffer, pv_buffer), 8);
        assert_eq!(size_of::<SecBufferDesc>(), 16);
        assert_eq!(size_of::<StreamSizes>(), 20);
        // SCHANNEL_CRED, x64: trailing DWORD block starts after 4 pointers.
        assert_eq!(offset_of!(SchannelCred, grbit_enabled_protocols), 56);
        assert_eq!(offset_of!(SchannelCred, dw_flags), 72);
        assert_eq!(size_of::<SchannelCred>(), 80);
    }

    #[test]
    fn error_mapping_buckets_cert_failures() {
        assert_eq!(
            map_handshake_error(0x8009_0325_u32 as i32), // SEC_E_UNTRUSTED_ROOT
            TlsError::CertInvalid
        );
        assert_eq!(
            map_handshake_error(0x800B_010F_u32 as i32), // CERT_E_CN_NO_MATCH
            TlsError::CertInvalid
        );
        assert_eq!(
            map_handshake_error(0x8009_0326_u32 as i32), // SEC_E_ILLEGAL_MESSAGE
            TlsError::Failed
        );
    }
}
