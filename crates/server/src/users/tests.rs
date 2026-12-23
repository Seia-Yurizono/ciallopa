#![allow(clippy::unwrap_used)]
use super::*;
use http::Method;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

/// Argon2 verifications started (unknown users included).
pub(super) static VERIFICATIONS: AtomicUsize = AtomicUsize::new(0);

fn store() -> (tempfile::TempDir, PathBuf, UserStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state").join("users.db");
    let s = UserStore::open(&path).unwrap();
    (dir, path, s)
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

// ---- USR: schema and storage ------------------------------------------------------------

#[test]
fn usr01_schema_v1_and_pragmas() {
    let (_d, path, s) = store();
    let c = lock(&s.writer);
    let q = |sql: &str| -> String {
        c.query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
            .map(|v| match v {
                rusqlite::types::Value::Integer(i) => i.to_string(),
                rusqlite::types::Value::Text(t) => t,
                other => format!("{other:?}"),
            })
            .unwrap()
    };
    assert_eq!(q("PRAGMA user_version"), "1");
    assert_eq!(q("PRAGMA journal_mode"), "wal");
    assert_eq!(q("PRAGMA busy_timeout"), "5000");
    assert_eq!(q("PRAGMA foreign_keys"), "1");
    assert_eq!(q("PRAGMA synchronous"), "2");
    assert_eq!(
        q("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('users', 'one_root')"),
        "2"
    );
    assert!(path.exists());
}

#[test]
fn usr02_file_modes_and_tightening() {
    let (d, path, s) = store();
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert_eq!(mode(&path), 0o600);
    drop(s);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    UserStore::open(&path).unwrap();
    assert_eq!(mode(&path), 0o600);
    // An existing parent keeps its mode.
    let shared = d.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    UserStore::open(&shared.join("u.db")).unwrap();
    assert_eq!(mode(&shared), 0o755);
}

#[test]
fn usr03_reopen_is_idempotent() {
    let (_d, path, s) = store();
    s.insert("ada", Role::Admin, "h").unwrap();
    drop(s);
    let s = UserStore::open(&path).unwrap();
    assert_eq!(s.list(true).unwrap()[0].username, "ada");
    let v: i64 = lock(&s.writer)
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 1);
}

#[test]
fn usr04_future_schema_is_refused() {
    let (_d, path, s) = store();
    lock(&s.writer)
        .pragma_update(None, "user_version", 2)
        .unwrap();
    drop(s);
    let e = UserStore::open(&path).err().unwrap().to_string();
    assert!(e.contains("unsupported users schema v2"), "{e}");
}

#[test]
fn usr05_06_one_root_and_unique_names_are_conflicts() {
    let (_d, _p, s) = store();
    s.insert("root", Role::Root, "h").unwrap();
    assert!(matches!(
        s.insert("other", Role::Root, "h"),
        Err(UserError::Conflict)
    ));
    assert!(matches!(
        s.insert("root", Role::Viewer, "h"),
        Err(UserError::Conflict)
    ));
    s.insert("ada", Role::Admin, "h").unwrap();
    assert!(matches!(
        s.insert("ada", Role::Viewer, "h"),
        Err(UserError::Conflict)
    ));
    assert!(s.has_root().unwrap());
}

#[test]
fn usr07_ids_are_never_reused() {
    let (_d, _p, s) = store();
    let (a, ..) = s.insert("a", Role::Viewer, "h").unwrap();
    let (b, ..) = s.insert("b", Role::Viewer, "h").unwrap();
    s.delete("b").unwrap();
    let (c, ..) = s.insert("c", Role::Viewer, "h").unwrap();
    assert_eq!((a, b, c), (1, 2, 3));
    s.delete("a").unwrap();
    s.delete("c").unwrap();
    let (d, ..) = s.insert("b", Role::Viewer, "h").unwrap();
    assert_eq!(d, 4);
}

/// F-5: epochs only move forward, so a stale cookie's epoch can never match again.
#[test]
fn usr08_session_epochs_are_monotonic_and_never_zero() {
    let mut e = first_epoch();
    assert!(e > 0);
    for _ in 0..10_000 {
        let next = next_epoch(e);
        assert!(next > e, "{next} after {e}");
        e = next;
    }
    for prev in [i64::MAX, i64::MAX - 1, i64::MAX - i64::from(u32::MAX)] {
        assert!(next_epoch(prev) > 0);
    }
    // Every rotation path writes a strictly greater epoch.
    let (_d, _p, s) = store();
    s.root_password(None, "h1").unwrap();
    let (id, mut epoch, _) = s.insert("vic", Role::Viewer, "h").unwrap();
    let root = s.credential("root").unwrap().unwrap();
    s.root_password(None, "h2").unwrap();
    assert!(s.credential("root").unwrap().unwrap().session_epoch > root.session_epoch);
    for _ in 0..50 {
        let new = s.change_password(id, epoch, "h").unwrap().unwrap();
        assert!(new > epoch);
        s.reset_password("vic", "h").unwrap();
        let reset = s.lookup(id).unwrap().unwrap().session_epoch;
        assert!(reset > new);
        epoch = reset;
    }
    // A stale epoch cannot change the password.
    assert_eq!(s.change_password(id, epoch - 1, "h").unwrap(), None);
}

#[test]
fn usr09_username_normalization() {
    assert_eq!(normalize_username(" Alice ").as_deref(), Some("alice"));
    assert_eq!(normalize_username("A_B-c.d").as_deref(), Some("a_b-c.d"));
    assert!(normalize_username(&"x".repeat(32)).is_some());
    assert_eq!(normalize_username("...").as_deref(), Some("..."));
    for bad in [
        "",
        "   ",
        "a b",
        "ä",
        "a/b",
        "Ａ",
        ".",
        "..",
        " .. ",
        &"x".repeat(33),
    ] {
        assert_eq!(normalize_username(bad), None, "{bad:?}");
    }
}

#[test]
fn usr10_usernames_are_never_updated() {
    let src = include_str!("../users.rs").to_ascii_lowercase();
    for stmt in src.split("update users set").skip(1) {
        let set = stmt.split(" where").next().unwrap();
        assert!(!set.contains("username"), "{set}");
    }
}

#[test]
fn usr11_role_serde_and_order() {
    for r in [Role::Viewer, Role::Admin, Role::Root] {
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(s, format!("\"{}\"", r.as_str()));
        assert_eq!(serde_json::from_str::<Role>(&s).unwrap(), r);
    }
    assert!(Role::Viewer < Role::Admin && Role::Admin < Role::Root);
    assert!(serde_json::from_str::<Role>("\"Root\"").is_err());
}

#[test]
fn usr12_password_policy() {
    assert!(!password_ok("Abcdefgh123"));
    assert!(password_ok("Abcdefgh1234"));
    assert!(password_ok(&format!("Aa1{}", "x".repeat(253))));
    assert!(!password_ok(&format!("Aa1{}", "x".repeat(254))));
    assert!(password_ok("密码密码密码密码密码Aa1"));
    assert!(!password_ok("abcdefgh1234"));
    assert!(password_ok(" Abcdefgh12 "));
    assert_eq!(
        serde_json::to_value(POLICY).unwrap(),
        serde_json::json!({"min_length": 12, "max_length": 256, "min_classes": 3})
    );
}

#[test]
fn usr13_generated_passwords() {
    let alphabet: Vec<u8> = [LOWER, UPPER, DIGIT, SPECIAL].concat();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..10_000 {
        let p = generate_password();
        assert_eq!(p.len(), 20);
        assert!(p.bytes().all(|b| alphabet.contains(&b)), "{p}");
        for set in [LOWER, UPPER, DIGIT, SPECIAL] {
            assert!(p.bytes().any(|b| set.contains(&b)), "{p}");
        }
        assert!(!p.contains(['0', 'O', '1', 'l', 'I', '"', '\'', '\\', ' ']));
        assert!(password_ok(&p));
        assert!(seen.insert(p));
    }
}

#[tokio::test]
async fn usr14_17_argon2id_parameters_and_dummy_hash() {
    let prefix = "$argon2id$v=19$m=19456,t=2,p=1$";
    let h = hash_password("Correct-Horse-9".into()).await;
    assert!(h.starts_with(prefix), "{h}");
    let salt = h[prefix.len()..].split('$').next().unwrap();
    assert_eq!(salt.len(), 22, "16-byte salt, base64 without padding");
    assert!(verify_password("Correct-Horse-9".into(), Some(h.clone())).await);
    assert!(!verify_password("correct-horse-9".into(), Some(h)).await);
    assert!(DUMMY_HASH.starts_with(prefix));
    let before = VERIFICATIONS.load(Ordering::SeqCst);
    assert!(!verify_password("anything".into(), None).await);
    assert!(VERIFICATIONS.load(Ordering::SeqCst) > before);
}

/// Concurrency probe for [`limited`]: jobs in flight and the high-water mark.
#[derive(Default)]
struct Probe {
    running: AtomicUsize,
    high: AtomicUsize,
}

impl Probe {
    fn enter(&self) {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.high.fetch_max(now, Ordering::SeqCst);
    }
    fn leave(&self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usr15_at_most_two_jobs_run_at_once() {
    let sem = Arc::new(Semaphore::new(2));
    let probe = Arc::new(Probe::default());
    let jobs: Vec<_> = (0..8)
        .map(|_| {
            let (sem, probe) = (sem.clone(), probe.clone());
            tokio::spawn(async move {
                limited(&sem, move || {
                    probe.enter();
                    std::thread::sleep(Duration::from_millis(30));
                    probe.leave();
                })
                .await
            })
        })
        .collect();
    for j in jobs {
        j.await.unwrap();
    }
    assert_eq!(probe.high.load(Ordering::SeqCst), 2);
}

/// F-2: aborting the request future must not free the permit of a job that still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usr16_permit_survives_cancellation() {
    let sem = Arc::new(Semaphore::new(2));
    let probe = Arc::new(Probe::default());
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let (started_tx, started) = tokio::sync::oneshot::channel();
    let first = {
        let (sem, probe) = (sem.clone(), probe.clone());
        tokio::spawn(async move {
            limited(&sem, move || {
                probe.enter();
                let _ = started_tx.send(());
                hold.recv().unwrap();
                probe.leave();
            })
            .await
        })
    };
    started.await.unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert_eq!(
        probe.running.load(Ordering::SeqCst),
        1,
        "the job still runs"
    );
    let more: Vec<_> = (0..2)
        .map(|_| {
            let (sem, probe) = (sem.clone(), probe.clone());
            tokio::spawn(async move {
                limited(&sem, move || {
                    probe.enter();
                    std::thread::sleep(Duration::from_millis(100));
                    probe.leave();
                })
                .await
            })
        })
        .collect();
    for j in more {
        tokio::time::timeout(Duration::from_secs(10), j)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(probe.high.load(Ordering::SeqCst), 2);
    release.send(()).unwrap();
    let _ = sem.acquire_many(2).await.unwrap();
}

#[test]
fn usr18_listing_hides_root_from_everyone_else() {
    let (_d, _p, s) = store();
    s.root_password(Some("zz-root"), "h").unwrap();
    s.insert("vic", Role::Viewer, "h").unwrap();
    s.insert("ada", Role::Admin, "h").unwrap();
    let names = |root| -> Vec<String> {
        s.list(root)
            .unwrap()
            .into_iter()
            .map(|u| u.username)
            .collect()
    };
    assert_eq!(names(false), ["ada", "vic"]);
    assert_eq!(names(true), ["ada", "vic", "zz-root"]);
    let row = serde_json::to_value(&s.list(true).unwrap()[0]).unwrap();
    let mut keys: Vec<_> = row.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "created_at_ms",
            "last_login_at_ms",
            "role",
            "updated_at_ms",
            "username"
        ]
    );
}

#[test]
fn usr19_targets_root_is_refused_and_timestamps_move() {
    let (_d, _p, s) = store();
    s.root_password(None, "h").unwrap();
    let (id, epoch, created) = s.insert("vic", Role::Viewer, "h").unwrap();
    assert_eq!(created.created_at_ms, created.updated_at_ms);
    for e in [
        s.set_role("root", Role::Admin).err(),
        s.reset_password("root", "h").err(),
        s.delete("root").err(),
    ] {
        assert!(matches!(e, Some(UserError::RootTarget)), "{e:?}");
    }
    assert!(matches!(
        s.set_role("nobody", Role::Admin),
        Err(UserError::NotFound)
    ));
    std::thread::sleep(Duration::from_millis(2));
    let changed = s.set_role("vic", Role::Admin).unwrap();
    assert!(changed.updated_at_ms > created.updated_at_ms);
    assert_eq!(changed.last_login_at_ms, None);
    // Role changes keep the epoch; a login stamps only last_login_at.
    assert_eq!(s.lookup(id).unwrap().unwrap().session_epoch, epoch);
    assert!(s.touch_login(id, epoch).unwrap());
    assert!(!s.touch_login(id, epoch + 1).unwrap());
    let after = &s.list(false).unwrap()[0];
    assert!(after.last_login_at_ms.is_some());
    assert_eq!(after.updated_at_ms, changed.updated_at_ms);
}

#[test]
fn usr20_readers_are_read_only_and_never_wait_for_the_writer() {
    let (_d, path, s) = store();
    let (id, ..) = s.insert("vic", Role::Viewer, "h").unwrap();
    let e = s.read(|c| c.execute("DELETE FROM users", []));
    assert!(e.is_err());
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| assert!(s.lookup(id).unwrap().is_some()));
        }
    });
    assert!(started.elapsed() < Duration::from_millis(1000));
    other.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn usr21_out_of_process_writes_are_seen_at_once() {
    let (_d, path, server) = store();
    let cli = UserStore::open(&path).unwrap();
    assert_eq!(cli.root_password(None, "h1").unwrap(), "root");
    let root = server.credential("root").unwrap().unwrap();
    let live = server.lookup(root.id).unwrap().unwrap();
    assert_eq!(live.session_epoch, root.session_epoch);
    cli.root_password(Some(" Root "), "h2").unwrap();
    assert!(server.lookup(root.id).unwrap().unwrap().session_epoch > live.session_epoch);
    // A different name is refused while root exists; a taken name is refused when creating.
    assert!(matches!(
        cli.root_password(Some("someone"), "h3"),
        Err(RootPasswordError::OtherRoot(n)) if n == "root"
    ));
    let (_d2, _p2, fresh) = store();
    fresh.insert("root", Role::Viewer, "h").unwrap();
    assert!(matches!(
        fresh.root_password(None, "h"),
        Err(RootPasswordError::Taken(_))
    ));
    assert!(matches!(
        fresh.root_password(Some("bad name"), "h"),
        Err(RootPasswordError::InvalidName(_))
    ));
    assert_eq!(fresh.root_password(Some("Boss"), "h").unwrap(), "boss");
}

#[test]
fn user_db_opens_lazily() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("a").join("users.db");
    let db = UserDb::new(path.clone());
    assert!(!path.exists());
    let s = db.get().unwrap();
    assert!(path.exists());
    assert!(Arc::ptr_eq(&s, &db.get().unwrap()));
}

// ---- ROLE: the single method + path gate -------------------------------------------------

#[test]
fn role01_gate_truth_table() {
    use Role::*;
    let get = Method::GET;
    let head = Method::HEAD;
    let post = Method::POST;
    let put = Method::PUT;
    let patch = Method::PATCH;
    let delete = Method::DELETE;
    // (method, path, viewer, admin, root)
    let table: &[(&Method, &str, bool, bool, bool)] = &[
        (&get, "/admin/v1/config", true, true, true),
        (&head, "/admin/v1/users", true, true, true),
        (&get, "/usage/v1/records", true, true, true),
        (&post, "/admin/v1/session/logout", true, true, true),
        (&post, "/admin/v1/session/password", true, true, true),
        (&put, "/admin/v1/config", false, true, true),
        (&post, "/admin/v1/config/validate", false, true, true),
        (&post, "/admin/v1/config/reload", false, true, true),
        (&post, "/admin/v1/proxy/test", false, true, true),
        (&post, "/admin/v1/accounts/a/refresh", false, true, true),
        (&patch, "/admin/v1/accounts/a", false, true, true),
        (&delete, "/admin/v1/accounts/a", false, true, true),
        (
            &post,
            "/admin/v1/accounts/a/reset-credits/consume",
            false,
            true,
            true,
        ),
        (&post, "/usage/v1/reset-credits/refresh", false, true, true),
        (&post, "/admin/v1/config/keys", false, false, true),
        (&put, "/admin/v1/config/keys/k", false, false, true),
        (&delete, "/admin/v1/config/keys/k", false, false, true),
        (&post, "/admin/v1/users", false, false, true),
        (&patch, "/admin/v1/users/vic", false, false, true),
        (&delete, "/admin/v1/users/vic", false, false, true),
        (
            &post,
            "/admin/v1/users/vic/reset-password",
            false,
            false,
            true,
        ),
        (&post, "/admin/v1/session/logoutx", false, true, true),
    ];
    for (m, p, v, a, r) in table {
        for (role, want) in [(Viewer, v), (Admin, a), (Root, r)] {
            assert_eq!(role.allows(m, p), *want, "{role:?} {m} {p}");
        }
    }
}

#[test]
fn role03_path_prefix_is_segment_exact() {
    assert!(is_path_prefix("/admin/v1/users", "/admin/v1/users"));
    assert!(is_path_prefix("/admin/v1/users/x", "/admin/v1/users"));
    assert!(!is_path_prefix("/admin/v1/usersx", "/admin/v1/users"));
    assert!(!is_path_prefix(
        "/admin/v1/config/keysx",
        "/admin/v1/config/keys"
    ));
    assert!(Role::Admin.allows(&Method::POST, "/admin/v1/config/keysx"));
    assert!(!Role::Viewer.allows(&Method::POST, "/admin/v1/config/keysx"));
}

#[test]
fn role05_capabilities_match_the_gate() {
    for role in [Role::Viewer, Role::Admin, Role::Root] {
        let can = role.can();
        assert_eq!(can.users, role.allows(&Method::POST, "/admin/v1/users"));
        assert_eq!(
            can.keys,
            role.allows(&Method::POST, "/admin/v1/config/keys")
        );
        assert_eq!(can.config, role.allows(&Method::PUT, "/admin/v1/config"));
        assert_eq!(
            can.accounts,
            role.allows(&Method::POST, "/admin/v1/accounts/x/refresh")
        );
    }
}
