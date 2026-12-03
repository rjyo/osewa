//! The C dialer (osewa.h `osewa_dialer`): an app's overlay route handed to
//! osewa (rjyo/moshi#829). Same layout and rules as rt-core's `RtDialer`,
//! so one struct serves both libraries: `ctx` retained per holder and
//! released when the last drops; each op keeps it alive until freed.

use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt;
use std::net::IpAddr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use osewa_carrier::overlay::{DialError, DialOp, Dialed, Dialer, Proto};

/// What a successful dial writes; the layout of `mo_dial_result`.
#[repr(C)]
pub struct DialResult {
    pub fd: i32,
    pub ctl_fd: i32,
    pub max_datagram: u32,
    pub reserved: u32,
    pub node_generation: u64,
    pub peer_ip: [c_char; 64],
}

type DialFn = unsafe extern "C" fn(*mut c_void, u64, *const c_char, i32, u16, u32, *mut DialResult, *mut c_char, usize) -> i32;

#[repr(C)]
pub struct CDialerStruct {
    pub dial: Option<DialFn>,
    pub op_new: Option<unsafe extern "C" fn(*mut c_void) -> u64>,
    pub op_cancel: Option<unsafe extern "C" fn(*mut c_void, u64)>,
    pub op_free: Option<unsafe extern "C" fn(*mut c_void, u64)>,
    pub retain: Option<unsafe extern "C" fn(*mut c_void)>,
    pub release: Option<unsafe extern "C" fn(*mut c_void)>,
    pub ctx: *mut c_void,
    pub route: *const c_char,
}

struct Ctx(*mut c_void);
unsafe impl Send for Ctx {}
unsafe impl Sync for Ctx {}

struct Inner {
    dial: DialFn,
    op_new: Option<unsafe extern "C" fn(*mut c_void) -> u64>,
    op_cancel: Option<unsafe extern "C" fn(*mut c_void, u64)>,
    op_free: Option<unsafe extern "C" fn(*mut c_void, u64)>,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
    ctx: Ctx,
    route: CString,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(r) = self.release {
            unsafe { r(self.ctx.0) };
        }
    }
}

pub struct CDialer {
    inner: Arc<Inner>,
    route: String,
}

impl fmt::Debug for CDialer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CDialer").field("route", &self.route).finish_non_exhaustive()
    }
}

impl CDialer {
    /// Copies and retains a C dialer; None for NULL or a NULL `dial`.
    ///
    /// # Safety
    /// d is NULL or valid; its route NULL or NUL-terminated.
    pub unsafe fn from_c(d: *const CDialerStruct) -> Option<Arc<dyn Dialer>> {
        let d = unsafe { d.as_ref() }?;
        let dial = d.dial?;
        let route = if d.route.is_null() { CString::default() } else { unsafe { CStr::from_ptr(d.route) }.to_owned() };
        if let Some(r) = d.retain {
            unsafe { r(d.ctx) };
        }
        Some(Arc::new(CDialer {
            route: route.to_string_lossy().into_owned(),
            inner: Arc::new(Inner { dial, op_new: d.op_new, op_cancel: d.op_cancel, op_free: d.op_free, release: d.release, ctx: Ctx(d.ctx), route }),
        }))
    }
}

impl Dialer for CDialer {
    fn route(&self) -> &str {
        &self.route
    }
    fn op(&self) -> Box<dyn DialOp> {
        let id = self.inner.op_new.map(|f| unsafe { f(self.inner.ctx.0) }).unwrap_or(0);
        Box::new(COp { d: self.inner.clone(), id })
    }
}

struct COp {
    d: Arc<Inner>,
    id: u64,
}

impl DialOp for COp {
    fn dial(&self, proto: Proto, port: u16, timeout: Duration) -> Result<Dialed, DialError> {
        let d = &self.d;
        let mut out = DialResult { fd: -1, ctl_fd: -1, max_datagram: 0, reserved: 0, node_generation: 0, peer_ip: [0; 64] };
        let mut err = [0 as c_char; 256];
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let rc = unsafe { (d.dial)(d.ctx.0, self.id, d.route.as_ptr(), proto as i32, port, ms, &mut out, err.as_mut_ptr(), err.len()) };
        if rc != 0 {
            err[255] = 0;
            let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned();
            return Err(DialError { code: rc, name: code_name(rc).into(), msg });
        }
        let fd = unsafe { OwnedFd::from_raw_fd(out.fd) };
        let ctl = (out.ctl_fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(out.ctl_fd) });
        out.peer_ip[63] = 0;
        let ip = unsafe { CStr::from_ptr(out.peer_ip.as_ptr()) }.to_string_lossy().into_owned();
        let peer_ip: IpAddr = ip.parse().map_err(|_| DialError { code: 14, name: "internal".into(), msg: format!("bad peer address {ip:?}") })?;
        if proto == Proto::Udp && ctl.is_none() {
            return Err(DialError { code: 14, name: "internal".into(), msg: "UDP dial without a liveness fd".into() });
        }
        Ok(Dialed { fd, ctl, max_datagram: out.max_datagram as usize, peer_ip })
    }

    fn cancel(&self) {
        if let (Some(f), true) = (self.d.op_cancel, self.id != 0) {
            unsafe { f(self.d.ctx.0, self.id) };
        }
    }
}

impl Drop for COp {
    fn drop(&mut self) {
        if let (Some(f), true) = (self.d.op_free, self.id != 0) {
            unsafe { f(self.d.ctx.0, self.id) };
        }
    }
}

fn code_name(code: i32) -> &'static str {
    match code {
        1 => "invalid",
        2 => "stale",
        3 => "canceled",
        4 => "timeout",
        5 => "not_running",
        6 => "needs_login",
        7 => "logging_required",
        8 => "unknown_name",
        9 => "peer_removed",
        10 => "subnet_route_unsupported",
        11 => "peer_offline",
        12 => "unreachable",
        13 => "busy",
        14 => "internal",
        15 => "unsupported_proto",
        _ => "unknown",
    }
}
