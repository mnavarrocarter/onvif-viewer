//! Persistent LAN viewer configuration. Passwords are stored only in the platform
//! secret store, which the caller supplies.
//! `load` and `save` perform blocking disk and secret store I/O; call them off the UI thread.

use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs::{self, OpenOptions},
    io,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    time::Duration,
};
use viewer_core::secrets::SecretStore;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Configuration to pass to the LAN server. Never log the password.
#[derive(Clone)]
pub struct Config {
    pub enabled: bool,
    /// The local address to listen on. The default, 0.0.0.0, accepts IPv4 connections
    /// on every interface; `::` usually accepts both IPv4 and IPv6.
    pub bind: IpAddr,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 8080,
            username: String::new(),
            password: String::new(),
        }
    }
}

fn error(message: &'static str) -> Error {
    io::Error::other(message).into()
}
fn db_error() -> Error {
    error("Cannot access LAN viewer settings. Check data directory permissions and disk space.")
}
fn secret_error() -> Error {
    error(
        "Cannot access the password store. Unlock GNOME Keyring and check that Secret Service is running.",
    )
}
fn delete_secret(secrets: &dyn SecretStore, key: &str) -> Result<(), Error> {
    secrets.delete(key).map_err(|_| secret_error())
}

fn directory() -> Result<PathBuf, Error> {
    let base = match std::env::var_os("XDG_DATA_HOME").filter(|p| Path::new(p).is_absolute()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| {
            error("Cannot locate LAN viewer settings. Set HOME or an absolute XDG_DATA_HOME.")
        })?)
        .join(".local/share"),
    };
    Ok(base.join("onvif-viewer"))
}

// Serialize readers and writers, including the lifetime of secret store references.
fn with_store<T>(f: impl FnOnce(&mut Connection) -> Result<T, Error>) -> Result<T, Error> {
    let dir = directory()?;
    fs::create_dir_all(&dir).map_err(|_| db_error())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("web-settings.lock"))
        .map_err(|_| db_error())?;
    lock.lock().map_err(|_| db_error())?;
    let mut db = Connection::open(dir.join("web-settings.sqlite3")).map_err(|_| db_error())?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|_| db_error())?;
    prepare(&db).map_err(|_| db_error())?;
    f(&mut db)
}

/// Creates the tables, and adds columns that older versions did not have.
fn prepare(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK(id=1), enabled INTEGER NOT NULL, port INTEGER NOT NULL, username TEXT NOT NULL, secret_key TEXT); CREATE TABLE IF NOT EXISTS secret_cleanup (secret_key TEXT PRIMARY KEY);")?;
    let has_bind: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('settings') WHERE name='bind_address')",
        [],
        |row| row.get(0),
    )?;
    if !has_bind {
        // NULL, in rows saved by older versions, means the default address.
        db.execute("ALTER TABLE settings ADD COLUMN bind_address TEXT", [])?;
    }
    Ok(())
}

/// Load settings, returning disabled defaults on a fresh installation.
/// A missing/inaccessible saved password is an error, never an empty fallback.
pub fn load(secrets: &dyn SecretStore) -> Result<Config, Error> {
    with_store(|db| {
        let row = db
            .query_row(
                "SELECT enabled, port, username, secret_key, bind_address FROM settings WHERE id=1",
                [],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, u16>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| db_error())?;
        let Some((enabled, port, username, key, bind)) = row else {
            return Ok(Config::default());
        };
        let bind = match bind {
            Some(bind) => bind
                .parse()
                .map_err(|_| error("The saved LAN viewer listen address is invalid."))?,
            None => Config::default().bind,
        };
        let password = match key {
            // A missing secret is an error, as it was when the password store reported it.
            Some(key) => secrets
                .get(&key)
                .map_err(|_| secret_error())?
                .ok_or_else(secret_error)?,
            None => String::new(),
        };
        let config = Config {
            enabled,
            bind,
            port,
            username,
            password,
        };
        validate(&config)?;
        Ok(config)
    })
}

/// Validate settings before enabling the server. Port zero is never persisted.
pub fn validate(config: &Config) -> Result<(), Error> {
    if config.port == 0 {
        return Err(error("Enter a port between 1 and 65535."));
    }
    if config.enabled && (config.username.is_empty() || config.password.is_empty()) {
        return Err(error(
            "Enter a username and password before enabling the LAN viewer.",
        ));
    }
    if config.username.contains(':') || config.username.chars().any(char::is_control) {
        return Err(error(
            "The username cannot contain a colon or control characters.",
        ));
    }
    Ok(())
}

/// The shortest password accepted when saving settings that enable the viewer.
pub const MIN_PASSWORD_CHARS: usize = 8;

/// `validate`, plus the rules for settings being saved: an enabled viewer needs a
/// password of at least `MIN_PASSWORD_CHARS` characters. Settings saved by older
/// versions are only checked with `validate`, so they keep loading and running.
pub fn validate_new(config: &Config) -> Result<(), Error> {
    validate(config)?;
    if config.enabled && config.password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(error("Use a password of at least 8 characters."));
    }
    Ok(())
}

/// Persist settings atomically with respect to other users of this API.
/// Old secrets are queued for cleanup so a failed secret deletion is retried.
pub fn save(config: &Config, secrets: &dyn SecretStore) -> Result<(), Error> {
    validate_new(config)?;
    with_store(|db| {
        let old: Option<String> = db
            .query_row("SELECT secret_key FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|_| db_error())?
            .flatten();
        // Retry previous cleanup before introducing another secret.
        let pending = {
            let mut statement = db
                .prepare("SELECT secret_key FROM secret_cleanup")
                .map_err(|_| db_error())?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|_| db_error())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|_| db_error())?
        };
        for key in pending {
            delete_secret(secrets, &key)?;
            db.execute("DELETE FROM secret_cleanup WHERE secret_key=?1", [&key])
                .map_err(|_| db_error())?;
        }
        let key = if config.password.is_empty() {
            None
        } else {
            let key = format!("web-viewer-{}", uuid::Uuid::new_v4());
            db.execute("INSERT INTO secret_cleanup VALUES (?1)", [&key])
                .map_err(|_| db_error())?;
            secrets
                .set(&key, &config.password)
                .map_err(|_| secret_error())?;
            Some(key)
        };
        let tx = db.transaction().map_err(|_| db_error())?;
        tx.execute("INSERT INTO settings (id, enabled, port, username, secret_key, bind_address) VALUES (1, ?1, ?2, ?3, ?4, ?5) ON CONFLICT(id) DO UPDATE SET enabled=excluded.enabled, port=excluded.port, username=excluded.username, secret_key=excluded.secret_key, bind_address=excluded.bind_address", params![config.enabled, config.port, config.username, key, config.bind.to_string()]).map_err(|_| db_error())?;
        if let Some(old) = old.as_deref() {
            tx.execute("INSERT OR IGNORE INTO secret_cleanup VALUES (?1)", [old])
                .map_err(|_| db_error())?;
        }
        if let Some(key) = key.as_deref() {
            tx.execute("DELETE FROM secret_cleanup WHERE secret_key=?1", [key])
                .map_err(|_| db_error())?;
        }
        tx.commit().map_err(|_| db_error())?;
        // The commit is authoritative; failed cleanup remains queued for retry.
        if let Some(old) = old.as_deref()
            && delete_secret(secrets, old).is_ok()
        {
            let _ = db.execute("DELETE FROM secret_cleanup WHERE secret_key=?1", [old]);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(enabled: bool, password: &str) -> Config {
        Config {
            enabled,
            bind: Config::default().bind,
            port: 8080,
            username: "user".into(),
            password: password.into(),
        }
    }

    #[test]
    fn new_settings_need_a_long_enough_password_when_enabled() {
        assert!(validate_new(&config(true, "1234567")).is_err());
        assert!(validate_new(&config(true, "12345678")).is_ok());
        // Characters, not bytes, are counted.
        assert!(validate_new(&config(true, "ñññññññ")).is_err());
        // A disabled viewer can keep, or clear, a short password.
        assert!(validate_new(&config(false, "short")).is_ok());
        assert!(validate_new(&config(false, "")).is_ok());
        assert!(validate_new(&config(true, "")).is_err());
        // Settings saved before the rule existed still load and run.
        assert!(validate(&config(true, "short")).is_ok());
    }

    #[test]
    fn older_settings_gain_a_default_listen_address() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE settings (id INTEGER PRIMARY KEY CHECK(id=1), enabled INTEGER NOT NULL, port INTEGER NOT NULL, username TEXT NOT NULL, secret_key TEXT); INSERT INTO settings VALUES (1, 1, 8080, 'user', NULL);").unwrap();
        prepare(&db).unwrap();
        // Preparing again leaves the schema as it is.
        prepare(&db).unwrap();
        let bind: Option<String> = db
            .query_row("SELECT bind_address FROM settings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(bind, None);
    }
}
