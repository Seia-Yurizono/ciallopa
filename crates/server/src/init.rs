//! `ciallopa init`: write a first config from the bundled example with a random API key.
//! The generated key and next command go
//! to stdout of this command only, never to the log.
use crate::host;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;

/// Overrides `listen` in the generated file (the container image sets `0.0.0.0:8317`).
pub const LISTEN_ENV: &str = "CIALLOPA_INIT_LISTEN";

const EXAMPLE: &str = include_str!("../../../config.example.toml");
const EXAMPLE_LISTEN: &str = "listen = \"127.0.0.1:8317\"";

#[derive(Debug)]
pub struct Generated {
    pub text: String,
    pub key: String,
    pub listen: SocketAddr,
}

/// The example config with `api_keys` replaced by one forwarding key (and `listen` by `listen`);
/// comments and layout stay as they are.
pub fn render(key: &str, listen: Option<SocketAddr>) -> Result<Generated, String> {
    let mut keys = 0;
    let mut listens = 0;
    let mut out = String::with_capacity(EXAMPLE.len() + 64);
    for line in EXAMPLE.lines() {
        if line.starts_with("api_keys = ") {
            keys += 1;
            out.push_str(&format!(
                "api_keys = [{{ label = \"default\", key = \"{key}\" }}]"
            ));
        } else if line == EXAMPLE_LISTEN && listen.is_some() {
            listens += 1;
            out.push_str(&format!(
                "listen = \"{}\"",
                listen.unwrap_or_else(default_listen)
            ));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if keys != 1 || (listen.is_some() && listens != 1) {
        return Err("bundled example config has an unexpected layout".into());
    }
    let cfg = ciallopa_core::Config::parse(&out).map_err(|e| format!("generated config: {e}"))?;
    Ok(Generated {
        text: out,
        key: key.to_string(),
        listen: cfg.listen,
    })
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8317))
}

/// `listen` from [`LISTEN_ENV`]: `None` when unset or empty.
pub fn listen_override() -> Result<Option<SocketAddr>, String> {
    match std::env::var(LISTEN_ENV) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| format!("{LISTEN_ENV}={v:?} is not an address like 0.0.0.0:8317")),
        _ => Ok(None),
    }
}

/// Write `text` to `path` with mode 0600, refusing to replace an existing file. A missing
/// parent directory is created with mode 0700.
pub fn write_new(path: &Path, text: &str) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let denied = |e: &std::io::Error, path: &Path| format!("cannot write {}: {e}", path.display());
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| denied(&e, dir))?;
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "config file {} already exists; not overwritten",
                    path.display()
                )
            } else {
                denied(&e, path)
            }
        })?;
    f.write_all(text.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| {
            let _ = std::fs::remove_file(path);
            denied(&e, path)
        })
}

fn chown_for_service(path: &Path) -> Result<(), String> {
    if host::euid() != Some(0) {
        return Ok(());
    }
    let Some(u) = host::service_user() else {
        return Ok(());
    };
    std::os::unix::fs::chown(path, Some(u.uid), Some(u.gid))
        .map_err(|e| format!("chown {} to {}: {e}", path.display(), host::SERVICE_USER))
}

/// `ciallopa init` for `path`: returns the text to print.
pub fn run(path: &Path) -> Result<String, String> {
    let listen = listen_override()?;
    let g = render(&crate::settings::gen_key(), listen)?;
    write_new(path, &g.text)?;
    if path == Path::new(host::DEB_CONFIG) {
        chown_for_service(path)?;
    }
    let p = path.display();
    Ok(format!(
        "Created {p} (listen {})\nAPI key (/v1): {}\nStart the server and open http://{}/ui (or run `ciallopa -c {p} root-password`) to create the root user.\nAdd a subscription on /ui/accounts or with `ciallopa -c {p} login`.\n",
        g.listen, g.key, g.listen,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_replaces_only_key_and_listen() {
        let g = render("sk-cpa-0123456789abcdef0123", None).unwrap();
        assert!(g.text.contains(
            "api_keys = [{ label = \"default\", key = \"sk-cpa-0123456789abcdef0123\" }]"
        ));
        assert!(g.text.contains(EXAMPLE_LISTEN));
        assert!(!g.text.contains(ciallopa_core::config::EXAMPLE_API_KEY));
        // Comments survive; everything but the key line is unchanged.
        let diff: Vec<_> = EXAMPLE
            .lines()
            .zip(g.text.lines())
            .filter(|(a, b)| a != b)
            .collect();
        assert_eq!(diff.len(), 1, "{diff:?}");
        assert_eq!(EXAMPLE.lines().count(), g.text.lines().count());
        assert!(g
            .text
            .contains("# API keys only authenticate the forwarding routes"));
        let c = ciallopa_core::Config::parse(&g.text).unwrap();
        assert_eq!(c.keys().len(), 1);
        assert_eq!(c.keys()[0].label, "default");
        assert!(c.advisories().is_empty(), "{:?}", c.advisories());

        let g = render(
            "sk-cpa-0123456789abcdef0123",
            Some("0.0.0.0:8317".parse().unwrap()),
        )
        .unwrap();
        assert!(g.text.contains("listen = \"0.0.0.0:8317\""));
        assert_eq!(g.listen.to_string(), "0.0.0.0:8317");
    }

    #[test]
    fn write_new_refuses_to_overwrite_and_sets_modes() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub").join("config.toml");
        write_new(&p, "a = 1\n").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&p), 0o600);
        assert_eq!(mode(p.parent().unwrap()), 0o700);
        let e = write_new(&p, "b = 2\n").unwrap_err();
        assert!(e.contains("already exists; not overwritten"), "{e}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a = 1\n");
    }

    #[test]
    fn init_generates_distinct_forwarding_keys() {
        let d = tempfile::tempdir().unwrap();
        let generate = |name| {
            let path = d.path().join(name);
            let output = run(&path).unwrap();
            let key = ciallopa_core::Config::load(&path).unwrap().keys().remove(0);
            assert!(output.contains(&format!("API key (/v1): {}", key.key)));
            assert!(!output.contains("Admin key"));
            key.key
        };
        assert_ne!(generate("a"), generate("b"));
    }
}
