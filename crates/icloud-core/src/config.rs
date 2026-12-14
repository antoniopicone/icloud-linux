//! `config.yaml`.
//!
//! The file format is the one the Python implementation used, so existing
//! configurations keep working. Two things are stricter on purpose: unknown
//! values for the mode options are rejected instead of silently replaced by a
//! default. A `password` key left by older versions is ignored: signing in
//! happens on icloud.com, and no password is ever stored.

use std::{
    fs,
    io::Write as _,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use icloud_api::DeleteMode;
use serde::{Deserialize, Serialize};

use crate::{
    dirs::Layout,
    error::{Error, Result},
};

/// How the remote tree is discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CrawlMode {
    /// List each folder the first time it is opened, like Finder does.
    #[default]
    Lazy,
    /// Crawl the whole drive at startup and on every refresh.
    Full,
}

/// When file contents are downloaded (only relevant to [`CrawlMode::Full`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WarmupMode {
    /// Fetch a file only when a person opens it or asks to download it.
    #[default]
    Lazy,
    /// Fetch everything eligible in the background once it is known. This
    /// mirrors the whole drive onto the disk; it has to be asked for.
    Background,
}

/// What happens when a path changed both here and on iCloud.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConflictMode {
    /// Keep the local version as `<name>.local-conflict-<timestamp>`.
    #[default]
    Copy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FuseOptions {
    /// Let other users see the mount. Needs `user_allow_other` in `/etc/fuse.conf`.
    pub allow_other: bool,
    /// Mount read-only.
    pub ro: bool,
    /// Accepted for compatibility; libfuse 3 always allows non-empty mount points.
    pub nonempty: bool,
}

impl Default for FuseOptions {
    fn default() -> Self {
        Self { allow_other: false, ro: false, nonempty: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Apple ID.
    pub username: String,
    pub cache_dir: PathBuf,
    pub cookie_dir: PathBuf,
    /// Where to mount, if not given on the command line.
    pub mount_dir: Option<PathBuf>,
    pub crawl_mode: CrawlMode,
    pub warmup_mode: WarmupMode,
    pub conflict_mode: ConflictMode,
    /// What a delete on the mount does on iCloud: `trash` (recoverable in
    /// "Recently Deleted") or `permanent`.
    pub delete_mode: DeleteMode,
    pub upload_interval_seconds: u64,
    pub remote_refresh_interval_seconds: u64,
    /// With `crawl_mode: lazy`, how long after its last use a folder is still
    /// refreshed in the background (default one hour). The root always is, and
    /// any folder is listed again when opened. 0 means only the root.
    pub refresh_recent_seconds: u64,
    pub warmup_workers: usize,
    /// Largest file, in bytes, that a thumbnail generator may cause to be
    /// downloaded (default 200 kB). Larger files get no preview until they
    /// are downloaded on purpose; 0 means no file is downloaded for a preview.
    pub preview_max_bytes: u64,
    /// Keep the browser profile used to sign in, so that a lapsed session can
    /// be renewed without a window while icloud.com remembers the browser.
    /// `false`: the profile is deleted after each sign-in.
    pub keep_browser_profile: bool,
    /// Allow-list of iCloud paths; empty means all.
    pub sync_paths: Vec<String>,
    /// Deny-list of iCloud paths; wins over `sync_paths`.
    pub exclude_paths: Vec<String>,
    /// `false`: no background polling; use `icloudctl sync` to pull changes.
    pub auto_sync: bool,
    pub fuse_options: FuseOptions,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            username: String::new(),
            cache_dir: PathBuf::from("~/.cache/icloud-linux"),
            cookie_dir: PathBuf::from("~/.config/icloud-linux/cookies"),
            mount_dir: None,
            crawl_mode: CrawlMode::default(),
            warmup_mode: WarmupMode::default(),
            conflict_mode: ConflictMode::default(),
            delete_mode: DeleteMode::Trash,
            upload_interval_seconds: 30,
            remote_refresh_interval_seconds: 300,
            refresh_recent_seconds: 3600,
            warmup_workers: 1,
            preview_max_bytes: crate::reader::DEFAULT_PREVIEW_MAX_BYTES,
            keep_browser_profile: true,
            sync_paths: Vec::new(),
            exclude_paths: Vec::new(),
            auto_sync: true,
            fuse_options: FuseOptions::default(),
        }
    }
}

impl Config {
    /// A configuration whose paths point into `layout`.
    pub fn for_layout(layout: &Layout) -> Self {
        Self { cache_dir: layout.cache_dir.clone(), cookie_dir: layout.cookie_dir(), ..Self::default() }
    }

    pub fn load(path: &Path, layout: &Layout) -> Result<Self> {
        let text =
            fs::read_to_string(path).map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display())))?;
        Self::parse(&text, layout).map_err(|e| match e {
            Error::Config(msg) => Error::Config(format!("{}: {msg}", path.display())),
            other => other,
        })
    }

    pub fn parse(yaml: &str, layout: &Layout) -> Result<Self> {
        // An empty file (or one with only comments) is a valid, all-defaults config.
        let mut config: Self = if yaml.trim().is_empty() {
            Self::for_layout(layout)
        } else {
            serde_yaml_ng::from_str(yaml).map_err(|e| Error::Config(e.to_string()))?
        };
        config.cache_dir = layout.expand(&config.cache_dir.to_string_lossy());
        config.cookie_dir = layout.expand(&config.cookie_dir.to_string_lossy());
        config.mount_dir = config.mount_dir.map(|p| layout.expand(&p.to_string_lossy()));
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.upload_interval_seconds == 0 || self.remote_refresh_interval_seconds == 0 {
            return Err(Error::Config("the sync intervals must be at least one second".into()));
        }
        if self.warmup_workers == 0 || self.warmup_workers > 16 {
            return Err(Error::Config("warmup_workers must be between 1 and 16".into()));
        }
        Ok(())
    }

    /// The user name, or an error saying how to set it.
    pub fn require_username(&self) -> Result<&str> {
        if self.username.trim().is_empty() {
            Err(Error::Config("no Apple ID configured: run `icloudctl auth`".into()))
        } else {
            Ok(self.username.trim())
        }
    }

    pub fn upload_interval(&self) -> Duration {
        Duration::from_secs(self.upload_interval_seconds)
    }

    pub fn refresh_interval(&self) -> Duration {
        Duration::from_secs(self.remote_refresh_interval_seconds)
    }

    /// The sync state database.
    pub fn state_db(&self) -> PathBuf {
        self.cache_dir.join("state.sqlite3")
    }

    /// The local mirror of the drive.
    pub fn mirror_dir(&self) -> PathBuf {
        self.cache_dir.join("mirror")
    }

    /// Serialise with mode 0600, atomically. Creates the parent directory
    /// with mode 0700.
    pub fn save(&self, path: &Path) -> Result<()> {
        let body = format!(
            "# icloud-linux configuration. See config.example.yaml in the repository for every option.\n{}",
            serde_yaml_ng::to_string(self).map_err(|e| Error::Config(e.to_string()))?
        );
        write_private_file(path, body.as_bytes())?;
        Ok(())
    }
}

/// Atomically write `bytes` to `path` with mode 0600.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("config");
    let pid = std::process::id();
    let tmp = loop {
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base}.{pid}.{seq}.tmp"));
        match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&candidate) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
                    let _ = fs::remove_file(&candidate);
                    return Err(err);
                }
                break candidate;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    };
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn layout() -> Layout {
        Layout::under(Path::new("/home/u"))
    }

    #[test]
    fn the_python_era_example_config_parses_unchanged() {
        let yaml = r#"
username: "me@example.com"
password: "secret"
cache_dir: "~/.cache/icloud-linux"
warmup_mode: "background"
conflict_mode: "copy"
upload_interval_seconds: 30
remote_refresh_interval_seconds: 300
warmup_workers: 1
cookie_dir: "~/.config/icloud-linux/cookies"
auto_sync: true
sync_paths:
  - /Downloads
exclude_paths:
  - /Downloads/Large Archive
fuse_options:
  allow_other: false
  ro: false
  nonempty: true
"#;
        let config = Config::parse(yaml, &layout()).unwrap();
        assert_eq!(config.username, "me@example.com");
        assert_eq!(config.cache_dir, PathBuf::from("/home/u/.cache/icloud-linux"));
        assert_eq!(config.crawl_mode, CrawlMode::Lazy, "new option defaults to lazy");
        assert_eq!(config.delete_mode, DeleteMode::Trash);
        assert_eq!(config.sync_paths, ["/Downloads"]);
        assert_eq!(config.mirror_dir(), PathBuf::from("/home/u/.cache/icloud-linux/mirror"));
    }

    #[test]
    fn an_empty_file_means_all_defaults() {
        let config = Config::parse("# nothing\n", &layout()).unwrap();
        assert_eq!(config.upload_interval_seconds, 30);
        assert!(config.auto_sync);
        assert_eq!(config.cache_dir, PathBuf::from("/home/u/.cache/icloud-linux"));
    }

    #[test]
    fn unknown_mode_values_are_errors_not_silent_defaults() {
        for bad in ["crawl_mode: turbo", "warmup_mode: never", "conflict_mode: overwrite", "delete_mode: shred"] {
            assert!(Config::parse(bad, &layout()).is_err(), "{bad}");
        }
    }

    #[test]
    fn nonsense_numbers_are_rejected() {
        assert!(Config::parse("upload_interval_seconds: 0", &layout()).is_err());
        assert!(Config::parse("remote_refresh_interval_seconds: 0", &layout()).is_err());
        assert!(Config::parse("warmup_workers: 0", &layout()).is_err());
        assert!(Config::parse("warmup_workers: 500", &layout()).is_err());
        assert!(Config::parse("upload_interval_seconds: -3", &layout()).is_err());
    }

    #[test]
    fn unknown_keys_are_tolerated_for_forward_compatibility() {
        assert!(Config::parse("some_future_option: 1\nusername: a", &layout()).is_ok());
    }

    #[test]
    fn a_password_left_by_an_older_version_is_ignored_and_dropped_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::under(dir.path());
        let config = Config::parse("username: a\npassword: hunter2", &layout).unwrap();
        assert!(!format!("{config:?}").contains("hunter2"));
        config.save(&layout.config_file()).unwrap();
        assert!(!fs::read_to_string(layout.config_file()).unwrap().contains("hunter2"));
    }

    #[test]
    fn saving_is_private_atomic_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::under(dir.path());
        let mut config = Config::for_layout(&layout);
        config.username = "me@example.com".into();
        config.sync_paths = vec!["/A".into()];
        config.crawl_mode = CrawlMode::Full;

        let path = layout.config_file();
        config.save(&path).unwrap();

        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(!path.with_extension("tmp").exists());

        let loaded = Config::load(&path, &layout).unwrap();
        assert_eq!(loaded.username, "me@example.com");
        assert_eq!(loaded.crawl_mode, CrawlMode::Full);
        assert_eq!(loaded.sync_paths, ["/A"]);
    }

    #[test]
    fn the_username_is_required_where_it_matters() {
        assert!(Config::default().require_username().is_err());
        let config = Config { username: "  me@x.com ".into(), ..Config::default() };
        assert_eq!(config.require_username().unwrap(), "me@x.com");
    }

    #[test]
    fn load_errors_name_the_file() {
        let err = Config::load(Path::new("/nonexistent/config.yaml"), &layout()).unwrap_err();
        assert!(err.to_string().contains("/nonexistent/config.yaml"));
    }
}
