//! `osewa server`.

use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use tokio::net::TcpListener;

use crate::{Config, LocalBoxFuture, Server};

/// How often the server retries binding an address that wasn't available at
/// startup (e.g. a VPN interface not yet up).
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

type BindFn = Rc<dyn Fn(String) -> LocalBoxFuture<'static, std::io::Result<TcpListener>>>;

/// Runs `osewa server [--listen addr] [--name name] [--no-compress]
/// [--no-forward] [--no-exec] [--no-quic]`; args are the arguments after
/// "server". Returns the process exit code.
pub fn main(args: &[String]) -> i32 {
    let (listen, mut cfg) = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    cfg.trace_dir = std::env::var("OSEWA_TRACE").unwrap_or_default();
    cfg.home = match osewa_paths::home_override().and_then(|h| osewa_paths::check_home(h.as_deref()).map(|()| h)) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("osewa server: {e}");
            return 2;
        }
    };
    if let Some(h) = &cfg.home {
        eprintln!("osewa server: {}={}: sessions' home instead of the account's", osewa_paths::HOME_OVERRIDE, h.display());
    }
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("osewa server: {e}");
            return 1;
        }
    };
    let local = tokio::task::LocalSet::new();
    let r = local.block_on(&rt, serve(listen, cfg, stop_signal()));
    // What the server logged last, before it goes.
    crate::log::flush(std::time::Duration::from_secs(1));
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("osewa server: {e}");
            1
        }
    }
}

/// Resolves on SIGINT or SIGTERM.
async fn stop_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// Reports whether args are valid `osewa server` flags, for commands that
/// start the server later, such as `osewa service install`.
pub fn check_args(args: &[String]) -> Result<(), String> {
    parse(args).map(|_| ())
}

pub(crate) fn parse(args: &[String]) -> Result<(Vec<String>, Config), String> {
    let usage_default = osewa_paths::server_listen().map(|v| v.join(", ")).unwrap_or_else(|_| format!(":{}", osewa_paths::server_port()));
    let mut fs = osewa_flag::FlagSet::new("server");
    fs.value("listen", &usage_default, "address to listen on (repeatable)")
        .value("name", "", "server name reported to clients (default hostname)")
        .bool("no-compress", false, "don't compress what is sent to clients")
        .bool("no-forward", false, "refuse forward.open (TCP forwarding)")
        .bool("no-exec", false, "refuse exec.start (commands without a terminal)")
        .bool("no-quic", false, "don't serve the QUIC carrier on UDP");
    let p = fs.parse(args).map_err(|e| format!("{e}\n{}", fs.usage()))?;
    if !p.args.is_empty() {
        return Err(format!("unexpected arguments {:?}", p.args));
    }
    let listen = match p.all("listen") {
        v if !v.is_empty() => v,
        _ => osewa_paths::server_listen().map_err(|e| format!("reading {}: {e}", osewa_paths::listen_path().display()))?,
    };
    if listen.iter().any(|a| a.trim().is_empty()) {
        return Err("empty --listen address".into());
    }
    let cfg = Config {
        name: p.str("name"),
        no_compress: p.bool("no-compress"),
        no_forward: p.bool("no-forward"),
        no_exec: p.bool("no-exec"),
        no_quic: p.bool("no-quic"),
        ..Default::default()
    };
    Ok((listen, cfg))
}

/// Runs a server with the user's identity, devices and run directory until
/// stop resolves.
pub(crate) async fn serve(listen: Vec<String>, cfg: Config, stop: impl Future<Output = ()>) -> Result<(), String> {
    let bind_fn: BindFn = Rc::new(|addr| Box::pin(async move { bind(&addr).await }));
    serve_with(listen, cfg, stop, bind_fn, RETRY_INTERVAL).await
}

pub(crate) async fn serve_with(
    listen: Vec<String>,
    mut cfg: Config,
    stop: impl Future<Output = ()>,
    bind_fn: BindFn,
    retry: Duration,
) -> Result<(), String> {
    let id = osewa_auth::Identity::load_or_create(&osewa_auth::identity_path()).map_err(|e| e.to_string())?;
    cfg.identity = Some(Rc::new(id));
    cfg.devices = Some(osewa_auth::Devices::new(osewa_auth::devices_path()));
    cfg.run_dir = osewa_paths::run_dir();
    let s: Rc<Server> = Server::new(cfg)?;
    let mut ready = Vec::new();
    let mut pending = Vec::new();
    for addr in listen {
        match bind_fn(addr.clone()).await {
            Ok(ln) => ready.push((addr, ln)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
                crate::log::log!("osewa server: listen tcp {addr}: bind: {}; will retry", osewa_execproc::error_text(&e));
                pending.push(addr);
            }
            Err(e) => {
                // Worded as v0 servers word it ("listen tcp ..."), which `osewa server
                // --daemon` relays.
                let op = if e.raw_os_error().is_some() { "bind: " } else { "" };
                return Err(format!("listen tcp {addr}: {op}{}", osewa_execproc::error_text(&e)));
            }
        }
    }
    let mut tasks = Vec::new();
    for (addr, ln) in ready {
        let s = s.clone();
        tasks.push(tokio::task::spawn_local(async move {
            let _ = serve_listener(s, addr, ln).await;
        }));
    }
    for addr in pending {
        let s = s.clone();
        let bind_fn = bind_fn.clone();
        tasks.push(tokio::task::spawn_local(retry_listener(s, addr, bind_fn, retry)));
    }
    stop.await;
    // close marks the server closed before it waits for exec processes
    // (whose SIGKILL needs us alive); listeners, polled beside it, drop at
    // once, so new connections are refused meanwhile.
    let ((), ()) = tokio::join!(s.close(), async {
        for t in tasks {
            let _ = t.await;
        }
    });
    Ok(())
}

async fn serve_listener(s: Rc<Server>, addr: String, ln: TcpListener) -> std::io::Result<()> {
    let mut quic = None;
    if !s.config().no_quic {
        // QUIC on the UDP port of the same number (docs/QUIC.md). A port
        // UDP can't have only loses the carrier.
        match ln.local_addr().and_then(std::net::UdpSocket::bind) {
            Err(e) => crate::log::log!("osewa server: no QUIC: listen udp {addr}: {e}"),
            Ok(sock) => {
                let s = s.clone();
                quic = Some(tokio::task::spawn_local(async move {
                    if let Err(e) = s.serve_quic(sock).await {
                        crate::log::log!("osewa server: no QUIC: {e}");
                    }
                }));
            }
        }
    }
    let r = s.serve(ln).await;
    // QUIC's clients hear of the close only once its endpoint sends it.
    if let Some(q) = quic {
        let _ = q.await;
    }
    r
}

async fn retry_listener(s: Rc<Server>, addr: String, bind_fn: BindFn, retry: Duration) {
    let mut last_err: Option<std::io::ErrorKind> = Some(std::io::ErrorKind::AddrNotAvailable);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(retry) => {}
            _ = s.closed() => return,
        }
        if s.is_closed() {
            return;
        }
        match bind_fn(addr.clone()).await {
            Ok(ln) => {
                crate::log::log!("osewa server: listening on {addr}");
                if let Err(e) = serve_listener(s, addr, ln).await {
                    crate::log::log!("osewa server: {e}");
                }
                return;
            }
            Err(e) => {
                if last_err != Some(e.kind()) {
                    let op = if e.raw_os_error().is_some() { "bind: " } else { "" };
                    crate::log::log!("osewa server: listen tcp {addr}: {op}{}; will retry", osewa_execproc::error_text(&e));
                    last_err = Some(e.kind());
                }
            }
        }
    }
}

/// Serves ln until stop resolves, then closes the server.
#[cfg(test)]
pub(crate) async fn serve_until(s: &Rc<Server>, ln: TcpListener, stop: impl Future<Output = ()>) -> std::io::Result<()> {
    let serving = s.serve(ln);
    tokio::pin!(serving);
    tokio::select! {
        r = &mut serving => {
            s.close().await;
            return r;
        }
        _ = stop => {}
    }
    // close marks the server closed before it waits for exec processes
    // (whose SIGKILL needs us alive); serving, polled beside it, drops the
    // listener at once, so new connections are refused meanwhile.
    let (r, ()) = tokio::join!(serving, s.close());
    r
}

/// Listens on addr: an empty host is every
/// address, IPv6 and IPv4 where the system has both.
async fn bind(addr: &str) -> std::io::Result<TcpListener> {
    match addr.strip_prefix(':') {
        Some(port) => match TcpListener::bind(format!("[::]:{port}")).await {
            Ok(ln) => Ok(ln),
            Err(_) => TcpListener::bind(format!("0.0.0.0:{port}")).await,
        },
        None => TcpListener::bind(addr).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_flags() {
        let (listen, cfg) = parse(&args(&["--listen", ":1", "--no-forward", "--no-exec", "--no-compress"])).unwrap();
        assert!(listen == [":1"] && cfg.no_forward && cfg.no_exec && cfg.no_compress && !cfg.no_quic);
        let (listen, _) = parse(&args(&["--listen", "127.0.0.1:7322", "--listen", "100.101.102.103:7322"])).unwrap();
        assert_eq!(listen, ["127.0.0.1:7322", "100.101.102.103:7322"]);
        assert!(check_args(&args(&["--no-exec"])).is_ok());
        assert!(check_args(&args(&["--bogus"])).is_err());
        assert!(check_args(&args(&["extra"])).is_err());
        assert!(check_args(&args(&["--listen", ""])).is_err());
        let (listen, cfg) = parse(&[]).unwrap();
        assert!(listen == [":7322"] && cfg.name.is_empty());
    }
}
