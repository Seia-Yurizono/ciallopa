//! Management users: the SQLite store (`ui.users_path`), the three roles and their single
//! method + path gate, the password policy and Argon2id hashing.
//!
//! Security boundary (design §8, F-1): every management request re-reads
//! `(username, role, session_epoch)` from this database by primary key before it runs. The
//! in-memory session map is hygiene only: evicting sessions on logout, reset, deletion or a
//! password change is not what revokes them. The live check is what makes an out-of-process
//! `ciallopa root-password`, a role change and a reset apply on the very next request. A reset
//! that lands between a login's epoch check and its session insert yields a cookie that this
//! check rejects on first use (accepted, F-3). Never cache role or epoch in the session.
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::Semaphore;

pub const USER_SCHEMA_VERSION: i64 = 1;
const READERS: usize = 4;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  username TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL CHECK(role IN ('root','admin','viewer')),
  password_hash TEXT NOT NULL,
  session_epoch INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  last_login_at INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS one_root ON users(role) WHERE role = 'root';
";

// ---------------------------------------------------------------------------------------
// Roles and the method + path gate
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Admin,
    Root,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub config: bool,
    pub accounts: bool,
    pub keys: bool,
    pub users: bool,
}

/// `path` is `prefix` or below it (`/admin/v1/users/x`), never a sibling (`/admin/v1/usersx`).
pub fn is_path_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

impl Role {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Admin => "admin",
            Self::Root => "root",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "viewer" => Some(Self::Viewer),
            "admin" => Some(Self::Admin),
            "root" => Some(Self::Root),
            _ => None,
        }
    }

    /// What the page may offer; computed from the same table as [`Role::allows`].
    pub const fn can(self) -> Capabilities {
        match self {
            Self::Viewer => Capabilities {
                config: false,
                accounts: false,
                keys: false,
                users: false,
            },
            Self::Admin => Capabilities {
                config: true,
                accounts: true,
                keys: false,
                users: false,
            },
            Self::Root => Capabilities {
                config: true,
                accounts: true,
                keys: true,
                users: true,
            },
        }
    }

    /// The single role gate of every management and usage request.
    pub fn allows(self, method: &http::Method, path: &str) -> bool {
        if matches!(*method, http::Method::GET | http::Method::HEAD) {
            return true;
        }
        if *method == http::Method::POST
            && matches!(
                path,
                "/admin/v1/session/logout" | "/admin/v1/session/password"
            )
        {
            return true;
        }
        let can = self.can();
        if is_path_prefix(path, "/admin/v1/users") {
            return can.users;
        }
        if is_path_prefix(path, "/admin/v1/config/keys") {
            return can.keys;
        }
        can.config && can.accounts
    }
}

// ---------------------------------------------------------------------------------------
// Usernames and passwords
// ---------------------------------------------------------------------------------------

/// Trimmed, ASCII-lowercased username, if it is 1..=32 bytes of `a-z 0-9 . _ -` and not a
/// URL dot-segment (`.`/`..` would be resolved away in `/admin/v1/users/{username}`).
pub fn normalize_username(s: &str) -> Option<String> {
    let u = s.trim().to_ascii_lowercase();
    let ok = (1..=32).contains(&u.len())
        && u != "."
        && u != ".."
        && u.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'));
    ok.then_some(u)
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct PasswordPolicy {
    pub min_length: usize,
    pub max_length: usize,
    pub min_classes: u8,
}

pub const POLICY: PasswordPolicy = PasswordPolicy {
    min_length: 12,
    max_length: 256,
    min_classes: 3,
};

/// Length in Unicode scalar values (never trimmed) and at least 3 of 4 character classes:
/// ASCII lowercase, ASCII uppercase, ASCII digit, anything else.
pub fn password_ok(pw: &str) -> bool {
    let len = pw.chars().count();
    let classes = [
        pw.chars().any(|c| c.is_ascii_lowercase()),
        pw.chars().any(|c| c.is_ascii_uppercase()),
        pw.chars().any(|c| c.is_ascii_digit()),
        pw.chars().any(|c| !c.is_ascii_alphanumeric()),
    ];
    (POLICY.min_length..=POLICY.max_length).contains(&len)
        && classes.iter().filter(|c| **c).count() >= usize::from(POLICY.min_classes)
}

const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const DIGIT: &[u8] = b"23456789";
const SPECIAL: &[u8] = b"!#$%&*+-=?@^_~";

/// 20 characters from unambiguous alphabets (no `0 O 1 l I`, quotes, `\` or spaces) with all
/// four classes, shown once to the operator.
pub fn generate_password() -> String {
    use rand::seq::{IndexedRandom, SliceRandom};
    let mut rng = rand::rng();
    let all: Vec<u8> = [LOWER, UPPER, DIGIT, SPECIAL].concat();
    let mut out: Vec<u8> = [LOWER, UPPER, DIGIT, SPECIAL]
        .iter()
        .map(|set| *set.choose(&mut rng).expect("non-empty alphabet"))
        .collect();
    out.extend((0..16).map(|_| *all.choose(&mut rng).expect("non-empty alphabet")));
    out.shuffle(&mut rng);
    String::from_utf8(out).expect("ASCII alphabet")
}

fn argon2() -> argon2::Argon2<'static> {
    let params = argon2::Params::new(19_456, 2, 1, None).expect("valid Argon2 parameters");
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
}

fn hash_blocking(pw: &str) -> String {
    let raw: [u8; 16] = rand::random();
    let salt = SaltString::encode_b64(&raw).expect("16-byte salt");
    argon2()
        .hash_password(pw.as_bytes(), &salt)
        .expect("Argon2id hashing")
        .to_string()
}

fn verify_blocking(pw: &str, phc: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|h| argon2().verify_password(pw.as_bytes(), &h).is_ok())
}

/// Two Argon2id jobs at a time (~38 MiB peak).
static ARGON2_SEM: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));

/// Verified when the username is unknown, so a missing user costs the same as a wrong password.
static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| hash_blocking(&hex(&rand::random::<[u8; 32]>())));

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Runs `f` on the blocking pool under a permit of `sem`. The permit moves into the blocking
/// closure (F-2): dropping the returned future (a client disconnect) cannot free it while the
/// job still runs.
async fn limited<T: Send + 'static>(
    sem: &Arc<Semaphore>,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let permit = sem
        .clone()
        .acquire_owned()
        .await
        .expect("Argon2 semaphore is never closed");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .expect("Argon2 task panicked")
}

pub async fn hash_password(pw: String) -> String {
    limited(&ARGON2_SEM, move || hash_blocking(&pw)).await
}

/// `phc = None` verifies against [`DUMMY_HASH`] and always answers `false`.
pub async fn verify_password(pw: String, phc: Option<String>) -> bool {
    #[cfg(test)]
    tests::VERIFICATIONS.fetch_add(1, Ordering::SeqCst);
    limited(&ARGON2_SEM, move || match phc {
        Some(phc) => verify_blocking(&pw, &phc),
        None => {
            verify_blocking(&pw, &DUMMY_HASH);
            false
        }
    })
    .await
}

/// Builds the dummy hash ahead of the first login (startup, off the request path).
pub fn warm_up() {
    LazyLock::force(&DUMMY_HASH);
}

// ---------------------------------------------------------------------------------------
// Session epochs
// ---------------------------------------------------------------------------------------

/// First epoch of a new user: positive and far below `i64::MAX`.
fn first_epoch() -> i64 {
    1 + i64::from(rand::random::<u32>())
}

/// Strictly greater than `prev` (F-5): an old generation can never come back, so a stale cookie
/// can never match again. Wrapping (after ~2^31 rotations) restarts at a small positive value.
pub fn next_epoch(prev: i64) -> i64 {
    let step = 1 + i64::from(rand::random::<u32>());
    match prev.checked_add(step) {
        Some(e) if e > 0 => e,
        _ => step,
    }
}

// ---------------------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum UserError {
    /// `UNIQUE(username)` or `one_root`.
    Conflict,
    NotFound,
    /// The target is root (never changed through the users API).
    RootTarget,
    Db(String),
}

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict => f.write_str("username already exists"),
            Self::NotFound => f.write_str("unknown user"),
            Self::RootTarget => f.write_str("root cannot be changed here"),
            Self::Db(e) => write!(f, "users database: {e}"),
        }
    }
}

impl std::error::Error for UserError {}

impl From<rusqlite::Error> for UserError {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::ConstraintViolation) => Self::Conflict,
            _ => Self::Db(e.to_string()),
        }
    }
}

/// One user as the API shows it: no id, epoch or hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UserView {
    pub username: String,
    pub role: Role,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub last_login_at_ms: Option<i64>,
}

/// A row for login and password checks (server side only).
#[derive(Debug, Clone)]
pub struct Credential {
    pub id: i64,
    pub username: String,
    pub role: Role,
    pub password_hash: String,
    pub session_epoch: i64,
}

/// The live part of a user, read on every management request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub username: String,
    pub role: Role,
    pub session_epoch: i64,
}

fn now_ms() -> i64 {
    ciallopa_usage::now_ms()
}

fn role_of(s: String) -> rusqlite::Result<Role> {
    Role::parse(&s)
        .ok_or_else(|| rusqlite::Error::InvalidColumnType(0, s, rusqlite::types::Type::Text))
}

fn view(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserView> {
    Ok(UserView {
        username: r.get(0)?,
        role: role_of(r.get(1)?)?,
        created_at_ms: r.get(2)?,
        updated_at_ms: r.get(3)?,
        last_login_at_ms: r.get(4)?,
    })
}

const VIEW: &str = "SELECT username, role, created_at, updated_at, last_login_at FROM users";

/// SQLite `users.db`: one writer, four read-only WAL readers so session checks never wait
/// behind a write (or an out-of-process `ciallopa root-password`).
pub struct UserStore {
    writer: Mutex<Connection>,
    readers: [Mutex<Connection>; READERS],
    next: AtomicUsize,
}

fn lock(m: &Mutex<Connection>) -> std::sync::MutexGuard<'_, Connection> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Creates the parent (0700) and the file (0600), and tightens an existing file to 0600.
fn prepare_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!(path = %path.display(), error = %e, "cannot tighten users database permissions to 0600");
        }
    }
    Ok(())
}

impl UserStore {
    /// Opens (creating if missing) the database at schema v1.
    pub fn open(path: &Path) -> Result<Self, UserError> {
        prepare_file(path).map_err(|e| UserError::Db(format!("{}: {e}", path.display())))?;
        let writer = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        writer.busy_timeout(std::time::Duration::from_secs(5))?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        writer.pragma_update(None, "synchronous", "FULL")?;
        writer.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = writer.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        match version {
            0 => {
                writer.execute_batch(&format!(
                    "BEGIN IMMEDIATE;{SCHEMA}PRAGMA user_version = {USER_SCHEMA_VERSION};COMMIT;"
                ))?;
            }
            USER_SCHEMA_VERSION => {}
            v => {
                return Err(UserError::Db(format!(
                    "unsupported users schema v{v} (this build reads v{USER_SCHEMA_VERSION})"
                )))
            }
        }
        let reader = || -> Result<Mutex<Connection>, UserError> {
            let c = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            c.busy_timeout(std::time::Duration::from_secs(5))?;
            c.pragma_update(None, "query_only", "ON")?;
            Ok(Mutex::new(c))
        };
        Ok(Self {
            writer: Mutex::new(writer),
            readers: [reader()?, reader()?, reader()?, reader()?],
            next: AtomicUsize::new(0),
        })
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, UserError> {
        let i = self.next.fetch_add(1, Ordering::Relaxed) % READERS;
        Ok(f(&lock(&self.readers[i]))?)
    }

    fn write<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, UserError>,
    ) -> Result<T, UserError> {
        let mut c = lock(&self.writer);
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    pub fn has_root(&self) -> Result<bool, UserError> {
        self.read(|c| {
            c.prepare_cached("SELECT EXISTS(SELECT 1 FROM users WHERE role = 'root')")?
                .query_row([], |r| r.get(0))
        })
    }

    /// The live check of every management request (by primary key).
    pub fn lookup(&self, id: i64) -> Result<Option<Live>, UserError> {
        self.read(|c| {
            c.prepare_cached("SELECT username, role, session_epoch FROM users WHERE id = ?1")?
                .query_row([id], |r| {
                    Ok(Live {
                        username: r.get(0)?,
                        role: role_of(r.get(1)?)?,
                        session_epoch: r.get(2)?,
                    })
                })
                .optional()
        })
    }

    fn credential_where(
        &self,
        clause: &str,
        arg: &dyn rusqlite::ToSql,
    ) -> Result<Option<Credential>, UserError> {
        let sql = format!(
            "SELECT id, username, role, password_hash, session_epoch FROM users WHERE {clause}"
        );
        self.read(|c| {
            c.prepare_cached(&sql)?
                .query_row([arg], |r| {
                    Ok(Credential {
                        id: r.get(0)?,
                        username: r.get(1)?,
                        role: role_of(r.get(2)?)?,
                        password_hash: r.get(3)?,
                        session_epoch: r.get(4)?,
                    })
                })
                .optional()
        })
    }

    pub fn credential(&self, username: &str) -> Result<Option<Credential>, UserError> {
        self.credential_where("username = ?1", &username)
    }

    pub fn credential_by_id(&self, id: i64) -> Result<Option<Credential>, UserError> {
        self.credential_where("id = ?1", &id)
    }

    /// Ordered by username; root only when `with_root`.
    pub fn list(&self, with_root: bool) -> Result<Vec<UserView>, UserError> {
        let sql = if with_root {
            format!("{VIEW} ORDER BY username ASC")
        } else {
            format!("{VIEW} WHERE role != 'root' ORDER BY username ASC")
        };
        self.read(|c| c.prepare_cached(&sql)?.query_map([], view)?.collect())
    }

    /// Inserts a user. Duplicate name or a second root is [`UserError::Conflict`].
    pub fn insert(
        &self,
        username: &str,
        role: Role,
        hash: &str,
    ) -> Result<(i64, i64, UserView), UserError> {
        let epoch = first_epoch();
        self.write(|tx| {
            let now = now_ms();
            tx.execute(
                "INSERT INTO users (username, role, password_hash, session_epoch, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![username, role.as_str(), hash, epoch, now],
            )?;
            let id = tx.last_insert_rowid();
            Ok((
                id,
                epoch,
                UserView {
                    username: username.to_string(),
                    role,
                    created_at_ms: now,
                    updated_at_ms: now,
                    last_login_at_ms: None,
                },
            ))
        })
    }

    /// Login commit: true iff the row still has the epoch the password was checked against.
    pub fn touch_login(&self, id: i64, epoch: i64) -> Result<bool, UserError> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE users SET last_login_at = ?1 WHERE id = ?2 AND session_epoch = ?3",
                params![now_ms(), id, epoch],
            )? == 1)
        })
    }

    /// Self password change: the new epoch, or `None` when the epoch moved meanwhile.
    pub fn change_password(
        &self,
        id: i64,
        epoch: i64,
        hash: &str,
    ) -> Result<Option<i64>, UserError> {
        let new = next_epoch(epoch);
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE users SET password_hash = ?1, session_epoch = ?2, updated_at = ?3 WHERE id = ?4 AND session_epoch = ?5",
                params![hash, new, now_ms(), id, epoch],
            )?;
            Ok((n == 1).then_some(new))
        })
    }

    fn target(
        tx: &rusqlite::Transaction<'_>,
        username: &str,
    ) -> Result<(i64, Role, i64), UserError> {
        let row = tx
            .query_row(
                "SELECT id, role, session_epoch FROM users WHERE username = ?1",
                [username],
                |r| Ok((r.get(0)?, role_of(r.get(1)?)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            None => Err(UserError::NotFound),
            Some((_, Role::Root, _)) => Err(UserError::RootTarget),
            Some(t) => Ok(t),
        }
    }

    /// Role change of a non-root user. The epoch stays: open sessions follow the new role.
    pub fn set_role(&self, username: &str, role: Role) -> Result<UserView, UserError> {
        self.write(|tx| {
            let (id, ..) = Self::target(tx, username)?;
            tx.execute(
                "UPDATE users SET role = ?1, updated_at = ?2 WHERE id = ?3",
                params![role.as_str(), now_ms(), id],
            )?;
            Ok(tx.query_row(&format!("{VIEW} WHERE id = ?1"), [id], view)?)
        })
    }

    /// New password of a non-root user; rotates the epoch. Returns the user id.
    pub fn reset_password(&self, username: &str, hash: &str) -> Result<i64, UserError> {
        self.write(|tx| {
            let (id, _, epoch) = Self::target(tx, username)?;
            tx.execute(
                "UPDATE users SET password_hash = ?1, session_epoch = ?2, updated_at = ?3 WHERE id = ?4",
                params![hash, next_epoch(epoch), now_ms(), id],
            )?;
            Ok(id)
        })
    }

    /// Deletes a non-root user. Returns the user id.
    pub fn delete(&self, username: &str) -> Result<i64, UserError> {
        self.write(|tx| {
            let (id, ..) = Self::target(tx, username)?;
            tx.execute("DELETE FROM users WHERE id = ?1", [id])?;
            Ok(id)
        })
    }

    /// `ciallopa root-password`: resets root (any `requested` name must match it) or creates it.
    pub fn root_password(
        &self,
        requested: Option<&str>,
        hash: &str,
    ) -> Result<String, RootPasswordError> {
        let requested = match requested {
            Some(name) => Some(
                normalize_username(name)
                    .ok_or_else(|| RootPasswordError::InvalidName(name.trim().to_string()))?,
            ),
            None => None,
        };
        let mut c = lock(&self.writer);
        let tx = c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(UserError::from)?;
        let root: Option<(i64, String, i64)> = tx
            .query_row(
                "SELECT id, username, session_epoch FROM users WHERE role = 'root'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(UserError::from)?;
        let now = now_ms();
        let name = match root {
            Some((id, existing, epoch)) => {
                if requested.as_deref().is_some_and(|r| r != existing) {
                    return Err(RootPasswordError::OtherRoot(existing));
                }
                tx.execute(
                    "UPDATE users SET password_hash = ?1, session_epoch = ?2, updated_at = ?3 WHERE id = ?4",
                    params![hash, next_epoch(epoch), now, id],
                )
                .map_err(UserError::from)?;
                existing
            }
            None => {
                let name = requested.unwrap_or_else(|| "root".to_string());
                let taken: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
                        [&name],
                        |r| r.get(0),
                    )
                    .map_err(UserError::from)?;
                if taken {
                    return Err(RootPasswordError::Taken(name));
                }
                tx.execute(
                    "INSERT INTO users (username, role, password_hash, session_epoch, created_at, updated_at) VALUES (?1, 'root', ?2, ?3, ?4, ?4)",
                    params![name, hash, first_epoch(), now],
                )
                .map_err(UserError::from)?;
                name
            }
        };
        tx.commit().map_err(UserError::from)?;
        Ok(name)
    }
}

#[derive(Debug)]
pub enum RootPasswordError {
    InvalidName(String),
    OtherRoot(String),
    Taken(String),
    Db(UserError),
}

impl From<UserError> for RootPasswordError {
    fn from(e: UserError) -> Self {
        Self::Db(e)
    }
}

impl std::fmt::Display for RootPasswordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName(n) => write!(
                f,
                "invalid username {n:?}: 1-32 lowercase letters, digits, . _ -"
            ),
            Self::OtherRoot(n) => write!(
                f,
                "root already exists as '{n}'; omit --username to reset their password"
            ),
            Self::Taken(n) => write!(
                f,
                "username '{n}' is already taken by a non-root user; pass --username <other>"
            ),
            Self::Db(e) => write!(f, "{e}"),
        }
    }
}

/// The users database of a running server, opened on first use (never when the UI is off).
pub struct UserDb {
    path: PathBuf,
    store: Mutex<Option<Arc<UserStore>>>,
}

impl UserDb {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            store: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> Result<Arc<UserStore>, UserError> {
        let mut g = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &*g {
            return Ok(s.clone());
        }
        let s = Arc::new(UserStore::open(&self.path)?);
        *g = Some(s.clone());
        Ok(s)
    }
}

#[cfg(test)]
mod tests;
