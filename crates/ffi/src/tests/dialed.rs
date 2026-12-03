//! osewa_open_dialed: a session over an overlay route (rjyo/moshi#829). The
//! C dialer hands out socketpairs relayed to the test server; the session's
//! address is a logical overlay IP that must never be dialled.

use std::ffi::{c_char, c_void, CStr, CString};

use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

use super::*;
use crate::dialer::{CDialerStruct, DialResult};

struct Ctx {
    server: String,
    dials: AtomicU32,
    refs: AtomicI64,
}

/// Copies both ways between a and b until either side ends.
fn relay(a: UnixStream, b: std::net::TcpStream) {
    let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
    let (mut a, mut b) = (a, b);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut a2, &mut b2);
        let _ = b2.shutdown(std::net::Shutdown::Write);
    });
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut b, &mut a);
        let _ = a.shutdown(std::net::Shutdown::Write);
    });
}

unsafe extern "C" fn dial(
    ctx: *mut c_void,
    _op: u64,
    route: *const c_char,
    proto: i32,
    port: u16,
    _timeout_ms: u32,
    out: *mut DialResult,
    err: *mut c_char,
    errlen: usize,
) -> i32 {
    let c = unsafe { &*(ctx as *const Ctx) };
    assert_eq!(unsafe { CStr::from_ptr(route) }.to_str().unwrap(), "conn-1/route-a/net-x");
    if proto != 1 {
        let m = b"udp unsupported in this test\0";
        unsafe { std::ptr::copy_nonoverlapping(m.as_ptr() as *const c_char, err, m.len().min(errlen)) };
        return 15;
    }
    // The port comes from the logical address; the route decides the host.
    assert_eq!(port, 7777);
    c.dials.fetch_add(1, Ordering::SeqCst);
    let (near, far) = UnixStream::pair().unwrap();
    relay(far, std::net::TcpStream::connect(&c.server).unwrap());
    let out = unsafe { &mut *out };
    out.fd = near.into_raw_fd();
    out.ctl_fd = -1;
    let ip = b"100.64.0.7\0";
    unsafe { std::ptr::copy_nonoverlapping(ip.as_ptr() as *const c_char, out.peer_ip.as_mut_ptr(), ip.len()) };
    0
}
unsafe extern "C" fn retain(ctx: *mut c_void) {
    unsafe { &*(ctx as *const Ctx) }.refs.fetch_add(1, Ordering::SeqCst);
}
unsafe extern "C" fn release(ctx: *mut c_void) {
    unsafe { &*(ctx as *const Ctx) }.refs.fetch_sub(1, Ordering::SeqCst);
}

#[test]
fn open_dialed_runs_over_the_route_only() {
    let host = Host::new();
    let ctx = Box::new(Ctx { server: host.addr.clone(), dials: AtomicU32::new(0), refs: AtomicI64::new(0) });
    let route = CString::new("conn-1/route-a/net-x").unwrap();
    let d = CDialerStruct {
        dial: Some(dial),
        op_new: None,
        op_cancel: None,
        op_free: None,
        retain: Some(retain),
        release: Some(release),
        ctx: &*ctx as *const Ctx as *mut c_void,
        route: route.as_ptr(),
    };
    // A logical overlay address no OS socket could reach: only the dialer
    // can, and it ignores the host.
    let mut o = host.open_opts();
    o.addr = "100.64.0.7:7777".into();
    let r = Rec::new(80, 24);
    let mut s = Strings::default();
    let opts = c_opts(&o, &mut s);
    let mut err: *mut c_char = std::ptr::null_mut();
    let h = unsafe { osewa_open_dialed(&opts, &d, r.callbacks(), &mut err) };
    assert!(!h.is_null() && err.is_null());
    assert_eq!(r.wait_state(CONNECTED), None);
    send(h, "echo over-$((40+2))-overlay\r");
    r.wait_screen("over-42-overlay");
    assert!(ctx.dials.load(Ordering::SeqCst) >= 1);
    assert_eq!(ctx.refs.load(Ordering::SeqCst), 1, "the session holds the dialer");
    unsafe { osewa_close(h) };
    eventually("dialer released", || ctx.refs.load(Ordering::SeqCst) == 0, || format!("refs {}", ctx.refs.load(Ordering::SeqCst)));
}
