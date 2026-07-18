//! Windows-service (SCM) wrapper — hand-rolled advapi32 FFI, same discipline
//! as every other FFI module in this port: no `windows-service` crate, no
//! `windows-sys`, zero new vendored deps (`libadvapi32.a` ships with the GNU
//! toolchain).
//!
//! Three entry points, all driven from `main.rs`:
//! * [`run`] — `pingy-agent --service`: hands the process to the SCM via
//!   `StartServiceCtrlDispatcherW`. `service_main` loads the config, reports
//!   `RUNNING`, and blocks in [`serve`]; the control handler answers
//!   STOP/SHUTDOWN by reporting `STOP_PENDING` and calling
//!   [`Agent::shutdown`], which unwinds `serve` so `service_main` can report
//!   `STOPPED`.
//! * [`install`] / [`uninstall`] — `CreateServiceW` / `DeleteService`
//!   convenience verbs (need an elevated shell). The service runs as
//!   LocalSystem (the locked plan's choice), auto-start, with
//!   `binPath = "<this exe>" --service`.
//!
//! Callbacks receive no user pointer worth trusting across the dispatcher
//! boundary, so the running agent and status handle live in process-wide
//! statics — the SCM guarantees `service_main` runs once per process.

#![cfg(windows)]

use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};

use pingy_core::config::JsonTargetLoader;

use crate::server::{serve, Agent};

/// SCM-registered service name (`sc query PingyAgent`).
pub const SERVICE_NAME: &str = "PingyAgent";
const DISPLAY_NAME: &str = "Pingy Agent";
const DESCRIPTION: &str = "Probes configured targets (ICMP/TCP/HTTP) and serves live status to the Pingy widget over a named pipe.";

type Handle = isize;

const SERVICE_WIN32_OWN_PROCESS: u32 = 0x0000_0010;

// SERVICE_STATUS.dwCurrentState
const SERVICE_STOPPED: u32 = 1;
const SERVICE_START_PENDING: u32 = 2;
const SERVICE_STOP_PENDING: u32 = 3;
const SERVICE_RUNNING: u32 = 4;

// SERVICE_STATUS.dwControlsAccepted
const SERVICE_ACCEPT_STOP: u32 = 0x0000_0001;
const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x0000_0004;

// Control codes into the handler
const SERVICE_CONTROL_STOP: u32 = 1;
const SERVICE_CONTROL_INTERROGATE: u32 = 4;
const SERVICE_CONTROL_SHUTDOWN: u32 = 5;

const NO_ERROR: u32 = 0;
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
/// `StartServiceCtrlDispatcherW` outside an SCM-started process.
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: u32 = 1063;
/// Generic "service failed to start" win32 code for the config-load-failed
/// path (shows as a sensible message in the event log / `sc query`).
const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;

// SCM / install constants
const SC_MANAGER_CREATE_SERVICE: u32 = 0x0002;
const SC_MANAGER_CONNECT: u32 = 0x0001;
const SERVICE_AUTO_START: u32 = 2;
const SERVICE_ERROR_NORMAL: u32 = 1;
const DELETE: u32 = 0x0001_0000;
const SERVICE_CHANGE_CONFIG: u32 = 0x0002;
const SERVICE_CONFIG_DESCRIPTION: u32 = 1;

#[repr(C)]
struct ServiceStatus {
    service_type: u32,
    current_state: u32,
    controls_accepted: u32,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
    check_point: u32,
    wait_hint_ms: u32,
}

#[repr(C)]
struct ServiceTableEntryW {
    name: *const u16,
    proc_: Option<unsafe extern "system" fn(u32, *mut *mut u16)>,
}

#[repr(C)]
struct ServiceDescriptionW {
    description: *const u16,
}

#[link(name = "advapi32")]
extern "system" {
    fn StartServiceCtrlDispatcherW(lpServiceStartTable: *const ServiceTableEntryW) -> i32;
    fn RegisterServiceCtrlHandlerExW(
        lpServiceName: *const u16,
        lpHandlerProc: unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32,
        lpContext: *mut c_void,
    ) -> Handle;
    fn SetServiceStatus(hServiceStatus: Handle, lpServiceStatus: *const ServiceStatus) -> i32;

    fn OpenSCManagerW(
        lpMachineName: *const u16,
        lpDatabaseName: *const u16,
        dwDesiredAccess: u32,
    ) -> Handle;
    fn CreateServiceW(
        hSCManager: Handle,
        lpServiceName: *const u16,
        lpDisplayName: *const u16,
        dwDesiredAccess: u32,
        dwServiceType: u32,
        dwStartType: u32,
        dwErrorControl: u32,
        lpBinaryPathName: *const u16,
        lpLoadOrderGroup: *const u16,
        lpdwTagId: *mut u32,
        lpDependencies: *const u16,
        lpServiceStartName: *const u16,
        lpPassword: *const u16,
    ) -> Handle;
    fn OpenServiceW(hSCManager: Handle, lpServiceName: *const u16, dwDesiredAccess: u32) -> Handle;
    fn ChangeServiceConfig2W(hService: Handle, dwInfoLevel: u32, lpInfo: *mut c_void) -> i32;
    fn DeleteService(hService: Handle) -> i32;
    fn CloseServiceHandle(hSCObject: Handle) -> i32;
    fn GetLastError() -> u32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---- running as a service --------------------------------------------------

static AGENT: OnceLock<Arc<Agent>> = OnceLock::new();
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);

fn set_status(state: u32, controls_accepted: u32, win32_exit_code: u32, wait_hint_ms: u32) {
    let h = STATUS_HANDLE.load(Ordering::Acquire);
    if h == 0 {
        return;
    }
    let status = ServiceStatus {
        service_type: SERVICE_WIN32_OWN_PROCESS,
        current_state: state,
        controls_accepted,
        win32_exit_code,
        service_specific_exit_code: 0,
        check_point: 0,
        wait_hint_ms,
    };
    unsafe {
        SetServiceStatus(h, &status);
    }
}

unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            // Winding down = probe round finishing + client poll ticks; well
            // under a second, but give the SCM a generous hint.
            set_status(SERVICE_STOP_PENDING, 0, NO_ERROR, 5_000);
            if let Some(agent) = AGENT.get() {
                agent.shutdown();
            }
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let name_w = wide(SERVICE_NAME);
    let h = RegisterServiceCtrlHandlerExW(name_w.as_ptr(), control_handler, std::ptr::null_mut());
    if h == 0 {
        return; // nothing can be reported without a status handle
    }
    STATUS_HANDLE.store(h, Ordering::Release);
    set_status(SERVICE_START_PENDING, 0, NO_ERROR, 3_000);

    // Exe-relative config, exactly like console mode (portable layout).
    let agent = match Agent::new(JsonTargetLoader::new(None)) {
        Ok(a) => a,
        Err(_) => {
            set_status(SERVICE_STOPPED, 0, ERROR_SERVICE_SPECIFIC_ERROR, 0);
            return;
        }
    };
    let agent = AGENT.get_or_init(|| agent).clone();

    set_status(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        NO_ERROR,
        0,
    );

    let exit_code = match serve(agent, pingy_ipc::PIPE_NAME) {
        Ok(()) => NO_ERROR, // orderly shutdown() unwind
        Err(_) => ERROR_SERVICE_SPECIFIC_ERROR,
    };
    set_status(SERVICE_STOPPED, 0, exit_code, 0);
}

/// Hand the process to the SCM (`--service`). Blocks until every service in
/// the table has stopped. Fails with a friendly message when launched from a
/// console instead of by the SCM.
pub fn run() -> Result<(), String> {
    let name_w = wide(SERVICE_NAME);
    let table = [
        ServiceTableEntryW {
            name: name_w.as_ptr(),
            proc_: Some(service_main),
        },
        ServiceTableEntryW {
            name: std::ptr::null(),
            proc_: None,
        },
    ];
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok != 0 {
        return Ok(());
    }
    match unsafe { GetLastError() } {
        ERROR_FAILED_SERVICE_CONTROLLER_CONNECT => Err(format!(
            "--service is for the Service Control Manager, not a console.\n\
             Run without --service for console mode, or install the service\n\
             (pingy-agent install) and start it: sc start {SERVICE_NAME}"
        )),
        e => Err(format!(
            "service dispatcher failed: {}",
            io::Error::from_raw_os_error(e as i32)
        )),
    }
}

// ---- install / uninstall ---------------------------------------------------

struct ScHandle(Handle);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}

fn last_error(context: &str) -> String {
    let e = unsafe { GetLastError() };
    let msg = io::Error::from_raw_os_error(e as i32);
    if e == 5 {
        format!("{context}: {msg} — run from an elevated (administrator) shell")
    } else {
        format!("{context}: {msg}")
    }
}

/// Register the service (elevated shell required): LocalSystem, auto-start,
/// `binPath = "<this exe>" --service`.
pub fn install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve own path: {e}"))?;
    let bin_path = format!("\"{}\" --service", exe.display());

    let scm = unsafe {
        OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CREATE_SERVICE,
        )
    };
    if scm == 0 {
        return Err(last_error("cannot open the service control manager"));
    }
    let scm = ScHandle(scm);

    let svc = unsafe {
        CreateServiceW(
            scm.0,
            wide(SERVICE_NAME).as_ptr(),
            wide(DISPLAY_NAME).as_ptr(),
            SERVICE_CHANGE_CONFIG,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            wide(&bin_path).as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(), // LocalSystem
            std::ptr::null(),
        )
    };
    if svc == 0 {
        return Err(last_error(&format!("cannot create service {SERVICE_NAME}")));
    }
    let svc = ScHandle(svc);

    // Cosmetic; ignore failure.
    let desc_w = wide(DESCRIPTION);
    let mut desc = ServiceDescriptionW {
        description: desc_w.as_ptr(),
    };
    unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_DESCRIPTION,
            &mut desc as *mut _ as *mut c_void,
        );
    }

    println!("installed service {SERVICE_NAME} ({bin_path})");
    println!("start it with: sc start {SERVICE_NAME}");
    Ok(())
}

/// Unregister the service (elevated shell required). Deletion is deferred by
/// the SCM until the service is stopped and all handles close.
pub fn uninstall() -> Result<(), String> {
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if scm == 0 {
        return Err(last_error("cannot open the service control manager"));
    }
    let scm = ScHandle(scm);

    let svc = unsafe { OpenServiceW(scm.0, wide(SERVICE_NAME).as_ptr(), DELETE) };
    if svc == 0 {
        return Err(last_error(&format!("cannot open service {SERVICE_NAME}")));
    }
    let svc = ScHandle(svc);

    if unsafe { DeleteService(svc.0) } == 0 {
        return Err(last_error(&format!("cannot delete service {SERVICE_NAME}")));
    }
    println!("service {SERVICE_NAME} removed (takes effect once it is stopped)");
    Ok(())
}
