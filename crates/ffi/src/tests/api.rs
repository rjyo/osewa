//! Sessions through the C API: create, type, see, resize, close, reopen,
//! kill, exit, reconnect, and the refusals.

use super::*;

/// The whole life of a session as the app sees it: created, typed into,
/// resized, closed and reopened by id onto the same screen, then killed.
#[test]
fn open_type_resize_close_reopen_kill() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    assert_eq!(r.wait_state(CONNECTED), None);
    assert_eq!(r.states.lock().unwrap()[0], (CONNECTING, None), "first state");
    let id = r.wait_event("session")["id"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 32, "id {id:?}");

    send(h, "echo hi-$((40+2))\r");
    r.wait_screen("hi-42");
    // A rune cut between two sends is held back until it is whole.
    let rune = "é".as_bytes();
    assert_eq!(unsafe { osewa_send(h, b"echo a".as_ptr(), 6) }, 0);
    assert_eq!(unsafe { osewa_send(h, rune.as_ptr(), 1) }, 0);
    assert_eq!(unsafe { osewa_send(h, rune[1..].as_ptr(), 1) }, 0);
    send(h, "z\r");
    r.wait_screen("aéz\n");

    r.term.lock().unwrap().resize(100, 30).unwrap();
    unsafe { osewa_resize(h, 100, 30, 0, 0) };
    send(h, "stty size\r");
    r.wait_screen("30 100");

    let paste = CString::new("echo pasted").unwrap();
    assert_eq!(unsafe { osewa_paste(h, paste.as_ptr()) }, 0);
    send(h, "\r");
    r.wait_screen("pasted\n");

    // Stats come once a keystroke's round trip is measured.
    eventually("stats", || !r.stats.lock().unwrap().is_empty(), String::new);
    assert_eq!(r.stats.lock().unwrap()[0].1, "ws", "carrier");

    unsafe { osewa_close(h) };
    let calls = r.calls();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.calls(), calls, "callbacks after close");

    // Reopened by id onto a fresh terminal: the same screen comes back.
    let r2 = Rec::new(100, 30);
    let mut o = host.open_opts();
    o.session_id = Some(id.clone());
    (o.cols, o.rows) = (100, 30);
    let h = open(&o, &r2);
    r2.wait_state(CONNECTED);
    r2.wait_screen("hi-42");
    r2.wait_screen("30 100");
    assert_eq!(r2.wait_event("session")["id"], id.as_str());
    unsafe { osewa_kill(h) };

    // Killed (in the background): opening it again soon finds it gone.
    let last = Mutex::new(None);
    eventually(
        "the session gone",
        || {
            let r3 = Rec::new(80, 24);
            let h = open(&o, &r3);
            let st = r3.wait_state_any(&[CONNECTED, CLOSED]);
            unsafe { osewa_close(h) };
            *last.lock().unwrap() = r3.last_state();
            st == CLOSED
        },
        || format!("{:?}", last.lock().unwrap()),
    );
    // Gone, or (within the holder's exit retention) seen exiting.
    let why = last.lock().unwrap().clone().unwrap().1.unwrap_or_default();
    assert!(why.starts_with("ended: ") || why.starts_with("exit "), "detail {why:?}");
}

impl Rec {
    /// Waits for one of the states, and says which.
    #[track_caller]
    fn wait_state_any(&self, any: &[i32]) -> i32 {
        eventually("a state", || self.last_state().is_some_and(|s| any.contains(&s.0)), || format!("{:?}", self.states.lock().unwrap()));
        self.last_state().unwrap().0
    }
}

/// A program's exit closes with its code, after an exit event.
#[test]
fn exit_closes_with_code() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    r.wait_state(CONNECTED);
    send(h, "exit 3\r");
    assert_eq!(r.wait_state(CLOSED).as_deref(), Some("exit 3"));
    assert_eq!(r.wait_event("exit")["code"], 3);
    // Input after the end is refused, not queued forever.
    eventually("send refused", || unsafe { osewa_send(h, b"x".as_ptr(), 1) } != 0, String::new);
    unsafe { osewa_close(h) };
}

/// A server restart is a reconnect: RECONNECTING, then CONNECTED with the
/// session resumed where it was.
#[test]
fn reconnects_across_server_restart() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    r.wait_state(CONNECTED);
    send(h, "echo one\r");
    r.wait_screen("one\n");
    host.restart();
    eventually("reconnecting", || r.states.lock().unwrap().iter().any(|s| s.0 == RECONNECTING), || format!("{:?}", r.states.lock().unwrap()));
    r.wait_state(CONNECTED);
    send(h, "echo two\r");
    r.wait_screen("two\n");
    let s = r.screen();
    assert_eq!(s.lines().filter(|l| *l == "one").count(), 1, "repainted twice:\n{s}");
    unsafe { osewa_network_changed(h) };
    unsafe { osewa_close(h) };
}

/// A pause drops the connection without reporting it; wake resumes the
/// session, output made meanwhile included.
#[test]
fn pause_and_wake() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    r.wait_state(CONNECTED);
    send(h, "(sleep 1; echo paused-$((40+2))) &\r");
    let states = r.states.lock().unwrap().len();
    unsafe { osewa_pause(h) };
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!r.screen().contains("paused-42"), "output while paused:\n{}", r.screen());
    unsafe { osewa_wake(h) };
    r.wait_screen("paused-42");
    r.wait_state(CONNECTED);
    let after = r.states.lock().unwrap()[states..].to_vec();
    assert!(after.iter().all(|s| s.0 == CONNECTED), "states for a pause: {after:?}");
    unsafe { osewa_close(h) };
}

/// Returning from background via osewa_wake reclaims ownership when another
/// client took the session meanwhile, restoring this client's PTY size without
/// waiting for the user to type (rjyo/moshi#863).
#[test]
fn wake_reclaims_ownership_and_size() {
    let host = Host::new();
    let argv = serde_json::to_string(&[
        "/bin/sh",
        "-c",
        "trap 'echo winch:$(stty size)' WINCH; echo init:$(stty size); while true; do sleep 1; done",
    ])
    .unwrap();

    // Narrow client creates the session at 50x24.
    let ra = Rec::new(50, 24);
    let mut oa = host.open_opts();
    oa.client_id = "phone-a";
    oa.cols = 50;
    oa.rows = 24;
    oa.argv = Some(&argv);
    let ha = open(&oa, &ra);
    ra.wait_state(CONNECTED);
    let id = ra.wait_event("session")["id"].as_str().unwrap().to_string();
    ra.wait_screen("init:24 50");

    // Narrow client goes to background; wide client attaches and takes ownership.
    unsafe { osewa_pause(ha) };

    let rb = Rec::new(120, 40);
    let mut ob = host.open_opts();
    ob.client_id = "phone-b";
    ob.session_id = Some(id);
    ob.cols = 120;
    ob.rows = 40;
    let hb = open(&ob, &rb);
    rb.wait_state(CONNECTED);
    rb.wait_screen("winch:40 120");

    // Narrow client returns to foreground: wake reclaims ownership and resizes
    // the PTY back to 50x24 without any keyboard input.
    unsafe { osewa_wake(ha) };
    ra.wait_screen("winch:24 50");

    // Subsequent resizes from the returning client apply (it owns the session).
    ra.term.lock().unwrap().resize(60, 26).unwrap();
    unsafe { osewa_resize(ha, 60, 26, 0, 0) };
    ra.wait_screen("winch:26 60");

    // Input from the wide client takes ownership back. A later resize
    // from it must still apply while the narrow client stays foreground.
    send(hb, "x");
    rb.term.lock().unwrap().resize(110, 38).unwrap();
    unsafe { osewa_resize(hb, 110, 38, 0, 0) };
    ra.wait_screen("winch:38 110");

    unsafe { osewa_close(hb) };
    unsafe { osewa_close(ha) };
}

/// redraw repaints everything for a new view: a fresh terminal fed only
/// what came after it shows the screen. The repaint is one synchronized
/// update, so the view shows it at once rather than scrolling through the
/// history while it parses.
#[test]
fn redraw_repaints() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    r.wait_state(CONNECTED);
    send(h, "echo before\r");
    r.wait_screen("before\n");
    std::thread::sleep(Duration::from_millis(100));
    *r.term.lock().unwrap() = Terminal::new(80, 24, Options::default()).unwrap();
    let mark = r.out.lock().unwrap().len();
    unsafe { osewa_redraw(h) };
    r.wait_screen("before\n");
    let out = String::from_utf8_lossy(&r.out.lock().unwrap()[mark..]).into_owned();
    assert!(out.starts_with("\x1b[?2026h"), "redraw not synchronized: {out:?}");
    assert!(out.contains("\x1b[?2026l"), "synchronized redraw never ends: {out:?}");
    unsafe { osewa_close(h) };
}

/// Takes osewa_redraw_snapshot's snapshot as a view that restores snapshots
/// does: the restored terminal replaces the one output was going to.
unsafe extern "C" fn on_snapshot(ctx: *mut c_void, b: *const u8, n: usize) {
    let r = unsafe { &*(ctx as *const Rec) };
    let b = unsafe { std::slice::from_raw_parts(b, n) };
    let restored = osewa_ghostty::restore(b, osewa_ghostty::Callbacks::default()).expect("snapshot decodes");
    *r.term.lock().unwrap() = restored;
    r.out.lock().unwrap().extend_from_slice(b"<snapshot>");
}

/// redraw_snapshot hands a new view the whole terminal, scrollback
/// included, as one snapshot in order with the output: a fresh terminal
/// restored from it and fed only what came after shows both.
#[test]
fn redraw_snapshot_restores_screen_and_history() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    r.wait_state(CONNECTED);
    send(h, "seq 1 60; echo done-$((40+2))\r");
    r.wait_screen("done-42");
    std::thread::sleep(Duration::from_millis(100));
    *r.term.lock().unwrap() = Terminal::new(80, 24, Options::default()).unwrap();
    let mark = r.out.lock().unwrap().len();
    unsafe { osewa_redraw_snapshot(h, Some(on_snapshot), Arc::as_ptr(&r) as *mut c_void) };
    eventually("the snapshot", || r.out.lock().unwrap()[mark..].starts_with(b"<snapshot>"), String::new);
    r.wait_screen("done-42");
    let term = r.term.lock().unwrap();
    assert!(term.scrollback_rows() > 0, "no history restored:\n{}", term.text());
    drop(term);
    send(h, "echo after-$((40+3))\r");
    r.wait_screen("after-43");
    unsafe { osewa_close(h) };
}

/// The app's appearance reaches programs that ask for it: OSC 11 is
/// answered with its background.
#[test]
fn appearance_answers_color_queries() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let mut o = host.open_opts();
    o.appearance = Some(r##"{"color_scheme":"dark","fg":"#ffffff","bg":"#123456"}"##);
    let h = open(&o, &r);
    r.wait_state(CONNECTED);
    // The shell reads the holder's reply to OSC 11 and prints it, escaped.
    send(h, "stty raw -echo; printf '\\033]11;?\\033\\\\'; dd bs=1 count=12 2>/dev/null | od -c; stty sane\r");
    r.wait_screen("r   g   b   :   1   2");
    unsafe { osewa_close(h) };
}

/// A program that asks for colors first thing gets the app's. They go
/// with the create, ahead of the attach; in this process the attach is too
/// quick to lose that race (the holder's look_answers_from_the_start pins
/// it), so this checks the path end to end.
#[test]
fn appearance_answers_a_program_at_start() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let mut o = host.open_opts();
    o.appearance = Some(r##"{"color_scheme":"dark","bg":"#123456"}"##);
    let argv = serde_json::to_string(&["/bin/sh", "-c", r"printf '\033]11;?\033\\'; stty raw -echo; dd bs=1 count=12 2>/dev/null | od -c; sleep 30"]).unwrap();
    o.argv = Some(&argv);
    let h = open(&o, &r);
    r.wait_screen("r   g   b   :   1   2");
    unsafe { osewa_close(h) };
}

/// A session is a remote login to its programs: SSH_CONNECTION and
/// SSH_CLIENT name this connection, as sshd's would, so a program copies to
/// this device's clipboard (OSC 52) rather than the host's.
#[test]
fn session_env_says_remote_login() {
    let host = Host::new();
    let r = Rec::new(120, 24);
    let mut o = host.open_opts();
    o.cols = 120;
    let argv = serde_json::to_string(&["/bin/sh", "-c", "echo \"C=$SSH_CONNECTION|L=$SSH_CLIENT|T=${SSH_TTY%%[0-9]*}\"; sleep 30"]).unwrap();
    o.argv = Some(&argv);
    let h = open(&o, &r);
    let port = host.addr.rsplit(':').next().unwrap().to_string();
    let want = format!(" 127.0.0.1 {port}|L=127.0.0.1 ");
    r.wait_screen(&want);
    r.wait_screen(&format!(" {port}|T=/dev/"));
    unsafe { osewa_close(h) };
}

/// A device the server doesn't know is told so once, not retried forever.
#[test]
fn unenrolled_device_is_unauthorized() {
    let host = Host::new();
    let stranger = osewa_auth::Identity::generate();
    let r = Rec::new(80, 24);
    let mut o = host.open_opts();
    o.device = stranger.pkcs8();
    let h = open(&o, &r);
    let why = r.wait_state(CLOSED).unwrap_or_default();
    assert!(why.starts_with("unauthorized: "), "detail {why:?}");
    unsafe { osewa_close(h) };
}

/// A server that isn't the pinned one is refused the same way.
#[test]
fn wrong_server_key_is_unauthorized() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let mut o = host.open_opts();
    o.server_key = osewa_auth::encode_key(&osewa_auth::Identity::generate().public());
    let h = open(&o, &r);
    let why = r.wait_state(CLOSED).unwrap_or_default();
    assert!(why.starts_with("unauthorized: "), "detail {why:?}");
    unsafe { osewa_close(h) };
}

/// Nothing listening is not fatal: it stays CONNECTING, saying why.
#[test]
fn unreachable_keeps_connecting() {
    let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = ln.local_addr().unwrap().to_string();
    drop(ln);
    let host = Host::new();
    let r = Rec::new(80, 24);
    let mut o = host.open_opts();
    o.addr = addr;
    let h = open(&o, &r);
    eventually("a reason", || r.last_state().is_some_and(|s| s.0 == CONNECTING && s.1.is_some()), || format!("{:?}", r.states.lock().unwrap()));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(r.last_state().unwrap().0, CONNECTING);
    unsafe { osewa_close(h) };
}

/// Bad options fail osewa_open with why, before any connection.
#[test]
fn bad_options_fail_open() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    type Spoil = Box<dyn Fn(&mut Open)>;
    let cases: Vec<(&str, Spoil)> = vec![
        ("addr", Box::new(|o: &mut Open| o.addr = String::new())),
        ("server_key", Box::new(|o: &mut Open| o.server_key = "nope".into())),
        ("device_key", Box::new(|o: &mut Open| o.device = b"junk")),
        ("argv_json", Box::new(|o: &mut Open| o.argv = Some("[1]"))),
        ("appearance_json", Box::new(|o: &mut Open| o.appearance = Some(r#"{"color_scheme":"blue"}"#))),
    ];
    for (want, f) in cases {
        let mut o = host.open_opts();
        f(&mut o);
        let e = try_open(&o, &r).map(|_| ()).unwrap_err();
        assert!(e.contains(want), "{want}: {e}");
    }
    let mut err: *mut c_char = std::ptr::null_mut();
    assert!(unsafe { osewa_open(std::ptr::null(), r.callbacks(), &mut err) }.is_null());
    unsafe { osewa_string_free(err) };
    assert_eq!(r.calls(), 0, "callbacks for a failed open");
}

/// Keys: a generated one is a device key enroll takes.
#[test]
fn keys() {
    let mut len = 0usize;
    assert_eq!(unsafe { osewa_generate_key(std::ptr::null_mut(), 0, &mut len) }, -1);
    assert!(len > 32, "len {len}");
    let mut der = vec![0u8; len];
    assert_eq!(unsafe { osewa_generate_key(der.as_mut_ptr(), der.len(), &mut len) }, 0);
    let id = osewa_auth::Identity::from_pkcs8(der.clone()).unwrap();
    let p = unsafe { osewa_public_key(der.as_ptr(), der.len()) };
    assert!(!p.is_null());
    assert_eq!(unsafe { CStr::from_ptr(p) }.to_str().unwrap(), osewa_auth::encode_key(&id.public()));
    unsafe { osewa_string_free(p) };
    assert!(unsafe { osewa_public_key(b"junk".as_ptr(), 4) }.is_null());
}

#[test]
fn build_info() {
    let s = unsafe { CStr::from_ptr(osewa_build_info()) }.to_str().unwrap();
    assert_eq!(s, osewa_client::build_info());
    let v: serde_json::Value = serde_json::from_str(s).unwrap();
    assert_eq!(v["ghostty"], osewa_ghostty::COMMIT);
    assert_eq!(osewa_build_info(), osewa_build_info(), "not static");
}

/// osewa_send, osewa_resize and osewa_paste may be called from inside a
/// callback (osewa.h): they only queue.
#[test]
fn send_from_inside_a_callback() {
    static H: std::sync::atomic::AtomicPtr<OsewaSession> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
    static SENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    unsafe extern "C" fn answer(ctx: *mut c_void, b: *const u8, n: usize) {
        unsafe { on_output(ctx, b, n) };
        let h = H.load(std::sync::atomic::Ordering::SeqCst);
        if !h.is_null() && rec(ctx).screen().contains("ping-me\n") && !SENT.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let s = "echo pong-$((1+1))\r";
            unsafe {
                osewa_resize(h, 80, 24, 0, 0);
                assert_eq!(osewa_send(h, s.as_ptr(), s.len()), 0);
            }
        }
    }
    let host = Host::new();
    let r = Rec::new(80, 24);
    let mut cb = r.callbacks();
    cb.output = Some(answer);
    let o = host.open_opts();
    let mut s = Strings::default();
    let opts = OpenOptions {
        addr: s.add(&o.addr),
        server_key: s.add(&o.server_key),
        quic_port: 0,
        device_key: o.device.as_ptr(),
        device_key_len: o.device.len(),
        client_id: s.add("phone-test"),
        device_name: s.add("phone"),
        session_id: std::ptr::null(),
        argv_json: s.opt(o.argv),
        cwd: std::ptr::null(),
        cols: 80,
        rows: 24,
        width_px: 0,
        height_px: 0,
        predict: 1,
        tag: std::ptr::null(),
        appearance_json: std::ptr::null(),
    };
    let h = unsafe { osewa_open(&opts, cb, std::ptr::null_mut()) };
    assert!(!h.is_null());
    H.store(h, std::sync::atomic::Ordering::SeqCst);
    r.wait_state(CONNECTED);
    send(h, "echo ping-me\r");
    r.wait_screen("pong-2\n");
    H.store(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
    unsafe { osewa_close(h) };
}

/// A remote exit always ends in exactly one CLOSED "exit N", after the
/// exit event, whichever of the session's tasks sees the end first.
#[test]
fn exit_reports_closed_once() {
    let host = Host::new();
    for i in 0..10 {
        let r = Rec::new(80, 24);
        let h = open(&host.open_opts(), &r);
        r.wait_state(CONNECTED);
        send(h, &format!("exit {}\r", i + 1));
        assert_eq!(r.wait_state(CLOSED).as_deref(), Some(format!("exit {}", i + 1).as_str()), "run {i}");
        std::thread::sleep(Duration::from_millis(50));
        let log = r.log.lock().unwrap().clone();
        let closed: Vec<usize> = log.iter().enumerate().filter(|(_, l)| *l == "state 3").map(|(i, _)| i).collect();
        let exit = log.iter().position(|l| l == "event exit");
        assert!(closed.len() == 1 && exit.is_some_and(|e| e < closed[0]), "run {i}: {log:?}");
        unsafe { osewa_close(h) };
    }
}

/// Closing while a callback is calling osewa_send on the same session is
/// safe: close waits the callback out before freeing anything.
#[test]
fn close_while_callbacks_send() {
    unsafe extern "C" fn sending(ctx: *mut c_void, b: *const u8, n: usize) {
        unsafe { on_output(ctx, b, n) };
        let h = rec(ctx).h.load(std::sync::atomic::Ordering::SeqCst);
        for _ in 0..20 {
            let r = unsafe { osewa_send(h, b"".as_ptr(), 0) } + unsafe { osewa_send(h, b"\x1b[A".as_ptr(), 0) };
            assert!(r <= 0);
            unsafe { osewa_resize(h, 80, 24, 0, 0) };
        }
        let _ = unsafe { osewa_send(h, b":".as_ptr(), 1) };
    }
    let host = Host::new();
    for i in 0..20 {
        let r = Rec::new(80, 24);
        let mut cb = r.callbacks();
        cb.output = Some(sending);
        let o = host.open_opts();
        let mut s = Strings::default();
        let opts = OpenOptions {
            addr: s.add(&o.addr),
            server_key: s.add(&o.server_key),
            quic_port: 0,
            device_key: o.device.as_ptr(),
            device_key_len: o.device.len(),
            client_id: s.add("phone-test"),
            device_name: s.add("phone"),
            session_id: std::ptr::null(),
            // Output keeps coming, so callbacks are running as it closes;
            // what they type goes nowhere.
            argv_json: s.add(r#"["/bin/sh","-c","while :; do echo flood; done"]"#),
            cwd: std::ptr::null(),
            cols: 80,
            rows: 24,
            width_px: 0,
            height_px: 0,
            predict: 1,
            appearance_json: std::ptr::null(),
            tag: std::ptr::null(),
        };
        let h = unsafe { osewa_open(&opts, cb, std::ptr::null_mut()) };
        r.h.store(h, std::sync::atomic::Ordering::SeqCst);
        r.wait_screen("flood");
        std::thread::sleep(Duration::from_millis(i % 5));
        unsafe { osewa_kill(h) };
        let calls = r.calls();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(r.calls(), calls, "run {i}: callbacks after close");
    }
}

/// Input that can't drain (nothing to connect to yet) is bounded: past
/// INPUT_MAX outstanding, send refuses with OSEWA_ERR_FULL.
#[test]
fn input_is_bounded() {
    let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = ln.local_addr().unwrap().to_string();
    drop(ln);
    let host = Host::new();
    let r = Rec::new(80, 24);
    let mut o = host.open_opts();
    o.addr = addr;
    let h = open(&o, &r);
    let chunk = vec![b'a'; 64 << 10];
    let mut taken = 0;
    loop {
        match unsafe { osewa_send(h, chunk.as_ptr(), chunk.len()) } {
            0 => taken += chunk.len(),
            ERR_FULL => break,
            e => panic!("send: {e}"),
        }
        assert!(taken <= INPUT_MAX, "took {taken}");
    }
    assert_eq!(taken, INPUT_MAX, "took {taken}");
    let paste = CString::new("x").unwrap();
    assert_eq!(unsafe { osewa_paste(h, paste.as_ptr()) }, ERR_FULL);
    unsafe { osewa_close(h) };
}

/// A device revoked mid-session is refused on the redial: CLOSED
/// "unauthorized", not reconnecting forever.
#[test]
fn revoked_device_closes_unauthorized() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    r.wait_state(CONNECTED);
    host.revoke();
    host.restart();
    let why = r.wait_state(CLOSED).unwrap_or_default();
    assert!(why.starts_with("unauthorized: "), "detail {why:?}");
    unsafe { osewa_close(h) };
}

/// A device revoked while its first create is in flight: the connection
/// drops, every redial is refused, and that is CLOSED "unauthorized"
/// rather than waiting forever for a connection.
#[test]
fn revoked_during_create_closes_unauthorized() {
    let host = Host::with_spawn_delay(Duration::from_secs(3));
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    eventually("a create in flight", || host.spawning.load(std::sync::atomic::Ordering::SeqCst), String::new);
    host.revoke();
    host.restart();
    let why = r.wait_state(CLOSED).unwrap_or_default();
    assert!(why.starts_with("unauthorized: "), "detail {why:?}");
    assert!(!r.states.lock().unwrap().iter().any(|s| s.0 == CONNECTED), "{:?}", r.states.lock().unwrap());
    unsafe { osewa_close(h) };
}

/// A session whose holder is another build than the server (left behind by
/// an update) closes at once, saying it can't be attached, rather than
/// retrying forever; nothing it would send reaches the app, and
/// osewa_kill_id ends it.
#[test]
fn other_build_session_closes_and_kill_id_ends_it() {
    use std::sync::atomic::Ordering::SeqCst;
    let host = Host::new();
    let id = "ab".repeat(16);
    let old = host.old_holder(&id);
    let r = Rec::new(80, 24);
    let mut o = host.open_opts();
    o.session_id = Some(id.clone());
    let h = open(&o, &r);
    assert_eq!(r.wait_state_any(&[CLOSED]), CLOSED);
    let why = r.last_state().unwrap().1.unwrap_or_default();
    assert!(why.starts_with("incompatible: ") && why.contains("can't be attached"), "detail {why:?}");
    unsafe { osewa_close(h) };
    assert_eq!(old.attaches.load(SeqCst), 0, "an attach reached the other build's holder");

    kill_id(&o).unwrap();
    assert!(old.killed.load(SeqCst), "the kill didn't reach the holder");
}

/// osewa_kill_id ends a session by id, no attach needed; a session already
/// gone counts as killed, and the id is required.
#[test]
fn kill_id_ends_a_session() {
    let host = Host::new();
    let r = Rec::new(80, 24);
    let h = open(&host.open_opts(), &r);
    r.wait_state(CONNECTED);
    let id = r.wait_event("session")["id"].as_str().unwrap().to_string();
    unsafe { osewa_close(h) };

    let mut o = host.open_opts();
    o.session_id = Some(id);
    kill_id(&o).unwrap();
    let last = Mutex::new(None);
    eventually(
        "the session gone",
        || {
            let r = Rec::new(80, 24);
            let h = open(&o, &r);
            let st = r.wait_state_any(&[CONNECTED, CLOSED]);
            unsafe { osewa_close(h) };
            *last.lock().unwrap() = r.last_state();
            st == CLOSED
        },
        || format!("{:?}", last.lock().unwrap()),
    );
    let why = last.lock().unwrap().clone().unwrap().1.unwrap_or_default();
    assert!(why.starts_with("ended: ") || why.starts_with("exit "), "detail {why:?}");
    eventually("kill_id of a gone session", || kill_id(&o).is_ok(), String::new);

    let e = kill_id(&host.open_opts()).unwrap_err();
    assert!(e.contains("session_id is required"), "{e}");
}

/// A kill that doesn't come back in time still closes its connection: the
/// timeout drops the kill mid-request, and with it the Conn, whose tasks
/// would otherwise keep it open.
#[test]
fn kill_timed_out_closes_its_connection() {
    let host = Host::new();
    let id = "cd".repeat(16);
    let _mute = host.mute_holder(&id);
    let mut s = Strings::default();
    let opts = c_opts(&host.open_opts(), &mut s);
    let cfg = unsafe { crate::options::read(&opts) }.unwrap().cfg;
    osewa_client::block_on(async {
        let c = osewa_client::Conn::dial(cfg).await.unwrap();
        let watch = c.clone();
        let r = osewa_client::timeout(Duration::from_millis(300), crate::session::kill_on(c, &id)).await;
        assert!(r.is_none(), "the kill came back: {r:?}");
        assert!(osewa_client::timeout(Duration::from_secs(5), watch.done()).await.is_some(), "the connection outlived the timed-out kill");
    });
}

/// A tagged open with no session id reuses the live session this client
/// made with the tag; osewa_reconcile ends tags no longer kept, after which
/// the tag starts a new session.
#[test]
fn tag_reuses_and_reconcile_ends() {
    let host = Host::new();
    let mut o = host.open_opts();
    o.tag = Some("card-1");
    let first = |o: &Open| {
        let r = Rec::new(80, 24);
        let h = open(o, &r);
        r.wait_state(CONNECTED);
        let id = r.wait_event("session")["id"].as_str().unwrap().to_string();
        unsafe { osewa_close(h) };
        id
    };
    let a = first(&o);
    assert_eq!(first(&o), a, "the tag's live session wasn't reused");

    assert_eq!(reconcile(&o, &["card-1"]).unwrap(), Vec::<String>::new(), "a kept tag ended");
    assert_eq!(reconcile(&o, &[]).unwrap(), vec![a.clone()], "the dropped tag");
    let b = first(&o);
    assert_ne!(b, a, "an ended tag's session came back");

    let e = reconcile(&o, &["x"; 1025]).unwrap_err();
    assert!(e.contains("tags"), "too many tags: {e}");
}
