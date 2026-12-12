//! Locates osewa's per-user directories. The layout is protocol v0's, shared
//! by every osewa on a host, so they find each other's sockets and keys.

use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

mod account;

pub use account::{account, check_home, home_override, passwd_account, sandbox, sandbox_home, session_env, session_env_from, Account, HOME_OVERRIDE, REQUIRE_SANDBOX, RESERVED_PREFIX};

fn var(k: &str) -> Option<String> {
    env::var(k).ok().filter(|v| !v.is_empty())
}

/// Where holder sockets live: $XDG_RUNTIME_DIR/osewa, else
/// ~/.local/state/osewa/run. $OSEWA_RUN_DIR overrides both.
pub fn run_dir() -> PathBuf {
    if let Some(d) = var("OSEWA_RUN_DIR") {
        return d.into();
    }
    if let Some(d) = var("XDG_RUNTIME_DIR") {
        return Path::new(&d).join("osewa");
    }
    home().join(".local/state/osewa/run")
}

/// Holds keys, devices and known hosts: $OSEWA_CONFIG_DIR, else
/// $XDG_CONFIG_HOME/osewa, else ~/.config/osewa.
pub fn config_dir() -> PathBuf {
    if let Some(d) = var("OSEWA_CONFIG_DIR") {
        return d.into();
    }
    if let Some(d) = var("XDG_CONFIG_HOME") {
        return Path::new(&d).join("osewa");
    }
    home().join(".config/osewa")
}

/// The server's port when nothing else was chosen, TCP and UDP.
pub const DEFAULT_PORT: u16 = 7322;

/// Holds this user's server port, when it isn't [`DEFAULT_PORT`]: on a
/// host with several users, each runs a server, and the second can't have
/// the first's port.
pub fn port_path() -> PathBuf {
    config_dir().join("port")
}

/// Holds this user's server listen addresses (one per line), when they
/// aren't the default wildcard on [`server_port`].
pub fn listen_path() -> PathBuf {
    config_dir().join("listen")
}

/// The listen addresses saved in [`listen_path`], ignoring blank lines and
/// `#` comments; empty when the file does not exist or lists none. Returns
/// an error if the file exists but cannot be read, so a restricted server
/// never silently falls back to wildcard binding.
pub fn listen_addrs() -> io::Result<Vec<String>> {
    let s = match fs::read_to_string(listen_path()) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(s.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect())
}

/// Saves listen addresses to [`listen_path`] (one per line), creating the
/// private config directory if needed.
pub fn save_listen(addrs: &[String]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = config_dir();
    ensure(&dir)?;
    let path = listen_path();
    let tmp = dir.join(format!(".listen.{}", std::process::id()));
    let mut body = String::new();
    for a in addrs {
        let a = a.trim();
        if !a.is_empty() {
            body.push_str(a);
            body.push('\n');
        }
    }
    let r = (|| {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(body.as_bytes())?;
        fs::rename(&tmp, &path)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// The addresses this user's server listens on unless told otherwise: the
/// ones in [`listen_path`], else `:<port>` using [`server_port`].
pub fn server_listen() -> io::Result<Vec<String>> {
    let addrs = listen_addrs()?;
    if !addrs.is_empty() {
        return Ok(addrs);
    }
    Ok(vec![format!(":{}", server_port())])
}

/// The port this user's server listens on unless told otherwise: the port of
/// the first address in [`listen_path`], else [`port_path`], else
/// [`DEFAULT_PORT`].
pub fn server_port() -> u16 {
    if let Ok(addrs) = listen_addrs() {
        if let Some(p) = addrs.first().and_then(|a| port_of(a)) {
            return p;
        }
    }
    fs::read_to_string(port_path()).ok().and_then(|s| s.trim().parse().ok()).filter(|&p| p != 0).unwrap_or(DEFAULT_PORT)
}

fn port_of(addr: &str) -> Option<u16> {
    let port = if let Some(r) = addr.strip_prefix('[') {
        r.split_once("]:")?.1
    } else {
        let (h, p) = addr.rsplit_once(':')?;
        if h.contains(':') {
            return None;
        }
        p
    };
    port.parse().ok().filter(|&p| p != 0)
}

/// Creates dir with mode 0700 if it doesn't exist, then checks that it is a
/// real directory owned by this user that nobody else can use. Holder
/// sockets and keys live in these directories: whoever can write one could
/// plant a socket and read every keystroke.
pub fn ensure(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    check_private(dir)
}

/// Errors unless dir is a directory (not a symlink) owned by the current
/// user with no group or other permissions.
pub fn check_private(dir: &Path) -> io::Result<()> {
    let st = fs::symlink_metadata(dir)?;
    let fail = |msg: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
    if !st.is_dir() {
        return fail(format!("paths: {} is not a directory", dir.display()));
    }
    let uid = unsafe { libc::getuid() };
    if st.uid() != uid {
        return fail(format!("paths: {} is owned by uid {}, not {uid}", dir.display(), st.uid()));
    }
    let perm = st.permissions().mode() & 0o777;
    if perm & 0o077 != 0 {
        return fail(format!("paths: {} has mode {perm:o}; it must be private (chmod 700)", dir.display()));
    }
    Ok(())
}

/// The user's home directory, or / when there is none.
pub fn home() -> PathBuf {
    var("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // The environment is process-wide; tests that change it take turns.
    static ENV: Mutex<()> = Mutex::new(());

    fn set(k: &str, v: &str) {
        unsafe { env::set_var(k, v) }
    }

    #[test]
    fn dirs() {
        let _g = ENV.lock().unwrap();
        set("OSEWA_RUN_DIR", "/x/run");
        assert_eq!(run_dir(), Path::new("/x/run"));
        set("OSEWA_RUN_DIR", "");
        set("XDG_RUNTIME_DIR", "/run/user/1");
        assert_eq!(run_dir(), Path::new("/run/user/1/osewa"));
        set("XDG_RUNTIME_DIR", "");
        set("HOME", "/h");
        assert_eq!(run_dir(), Path::new("/h/.local/state/osewa/run"));
        set("OSEWA_CONFIG_DIR", "/c");
        assert_eq!(config_dir(), Path::new("/c"));
        set("OSEWA_CONFIG_DIR", "");
        set("XDG_CONFIG_HOME", "/xdg");
        assert_eq!(config_dir(), Path::new("/xdg/osewa"));
        set("XDG_CONFIG_HOME", "");
        assert_eq!(config_dir(), Path::new("/h/.config/osewa"));
    }

    /// #11: a server port saved for this user wins over the default; a
    /// file that doesn't hold one is ignored.
    #[test]
    fn server_port_from_file() {
        let _g = ENV.lock().unwrap();
        let d = tmp("port");
        set("OSEWA_CONFIG_DIR", d.to_str().unwrap());
        assert_eq!(server_port(), DEFAULT_PORT, "no file");
        for (text, want) in [("7323\n", 7323), (" 7400 ", 7400), ("0\n", DEFAULT_PORT), ("nope", DEFAULT_PORT), ("99999", DEFAULT_PORT)] {
            fs::write(port_path(), text).unwrap();
            assert_eq!(server_port(), want, "{text:?}");
        }
        set("OSEWA_CONFIG_DIR", "");
    }

    #[test]
    fn server_listen_from_file() {
        let _g = ENV.lock().unwrap();
        let d = tmp("listen");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        set("OSEWA_CONFIG_DIR", d.to_str().unwrap());
        assert_eq!(listen_addrs().unwrap(), Vec::<String>::new());
        assert_eq!(server_listen().unwrap(), vec![format!(":{DEFAULT_PORT}")]);

        save_listen(&["127.0.0.1:7400".into(), "100.101.102.103:7400".into()]).unwrap();
        assert_eq!(listen_addrs().unwrap(), vec!["127.0.0.1:7400", "100.101.102.103:7400"]);
        assert_eq!(server_listen().unwrap(), vec!["127.0.0.1:7400", "100.101.102.103:7400"]);
        assert_eq!(server_port(), 7400);

        fs::write(listen_path(), "\n# loopback and tailscale\n  [::1]:7500 \n\n").unwrap();
        assert_eq!(server_listen().unwrap(), vec!["[::1]:7500"]);
        assert_eq!(server_port(), 7500);

        fs::write(listen_path(), "# empty\n\n").unwrap();
        assert_eq!(server_listen().unwrap(), vec![format!(":{DEFAULT_PORT}")]);
        assert_eq!(server_port(), DEFAULT_PORT);

        fs::set_permissions(listen_path(), fs::Permissions::from_mode(0o000)).unwrap();
        assert!(listen_addrs().is_err(), "unreadable listen file must error");
        assert!(server_listen().is_err(), "unreadable listen file must not fall back");
        fs::set_permissions(listen_path(), fs::Permissions::from_mode(0o600)).unwrap();
        set("OSEWA_CONFIG_DIR", "");
    }

    fn tmp(name: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("osewa-paths-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn ensure_makes_private_dirs() {
        let d = tmp("ensure").join("a/b");
        ensure(&d).unwrap();
        assert_eq!(fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn rejects_shared_dirs() {
        let base = tmp("shared");
        let open = base.join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure(&open).is_err(), "0755 dir accepted");
        let file = base.join("file");
        fs::write(&file, b"").unwrap();
        assert!(ensure(&file).is_err(), "file accepted");
        let private = base.join("priv");
        fs::create_dir(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        assert!(check_private(&link).is_err(), "symlink accepted");
        check_private(&private).unwrap();
        assert!(check_private(&base.join("missing")).is_err());
    }
}
