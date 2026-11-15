//! Finding and layering configuration files.
//!
//! The load order is fixed: built-in defaults, the system file, the user file,
//! the active profile (including anything it extends), the environment and
//! finally explicit command-line overrides. Everything is merged as TOML
//! tables, so a profile only needs to name the keys it changes.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use toml::map::Entry;
use toml::{Table, Value};

use crate::config::{Config, DEFAULT_PROFILE, valid_profile_name};
use crate::error::{ConfigError, Result};

/// The deepest `extends` chain the loader accepts.
///
/// A chain this long is already pathological; the cap exists so a runaway or
/// hostile chain returns an error instead of exhausting the stack.
const MAX_PROFILE_DEPTH: usize = 32;

/// Where the system, user and profile files live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub system: PathBuf,
    pub user: PathBuf,
    pub profiles: PathBuf,
}

impl ConfigPaths {
    /// Resolve the standard locations for this machine.
    ///
    /// `OVVC_CONFIG_DIR` wins over the platform configuration directory so a
    /// portable install or a test harness can keep everything in one place.
    pub fn discover() -> Result<Self> {
        let config_dir = std::env::var_os("OVVC_CONFIG_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                directories::ProjectDirs::from("org", "ovvc", "ovvc")
                    .map(|project| project.config_dir().to_path_buf())
            })
            .ok_or(ConfigError::NoConfigDir)?;

        let system = std::env::var_os("OVVC_SYSTEM_CONFIG")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/ovvc/config.toml"));

        Ok(Self::with_roots(config_dir, system))
    }

    /// Build the paths for an explicit configuration directory and system
    /// file. Used by tests and by a portable install.
    pub fn with_roots(config_dir: PathBuf, system: PathBuf) -> Self {
        let profiles = config_dir.join("profiles");
        let user = config_dir.join("config.toml");
        Self {
            system,
            user,
            profiles,
        }
    }

    /// The file backing a named profile.
    pub fn profile(&self, name: &str) -> PathBuf {
        self.profiles.join(format!("{name}.toml"))
    }
}

/// Values supplied on the command line, which beat every file and the
/// environment.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    /// An explicit configuration file used in place of the user file.
    pub config: Option<PathBuf>,
    /// The profile to apply.
    pub profile: Option<String>,
    /// Override the data directory.
    pub data_dir: Option<PathBuf>,
    /// Override the control socket path.
    pub socket: Option<PathBuf>,
    /// Override the client theme.
    pub theme: Option<String>,
}

/// Which kind of file a [`ConfigSource`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigLayer {
    System,
    User,
    Profile,
    Explicit,
}

/// A file considered during loading, whether or not it was present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSource {
    pub path: PathBuf,
    pub layer: ConfigLayer,
    pub present: bool,
}

/// The fully merged configuration plus enough provenance to explain it.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedConfig {
    pub config: Config,
    pub defaults: Config,
    pub sources: Vec<ConfigSource>,
    pub profile_chain: Vec<String>,
}

impl LoadedConfig {
    /// Flattened keys whose effective value differs from the built-in default.
    ///
    /// This is what `ovvc config diff` prints: only what the user changed, with
    /// the value that is actually in force after every layer.
    pub fn diff(&self) -> BTreeMap<String, String> {
        let defaults = flatten_config(&self.defaults);
        let effective = flatten_config(&self.config);
        effective
            .into_iter()
            .filter(|(key, value)| defaults.get(key) != Some(value))
            .collect()
    }
}

/// Load and validate the configuration.
pub fn load(paths: &ConfigPaths, overrides: Overrides) -> Result<LoadedConfig> {
    let defaults = Config::default();
    let mut merged =
        Value::try_from(&defaults).map_err(|error| ConfigError::Serialize(error.to_string()))?;
    let mut sources = Vec::new();

    // The system file is recorded even when absent so `config show --sources`
    // can say where ovvc looked.
    let system_present = config_file_present(&paths.system)?;
    sources.push(ConfigSource {
        path: paths.system.clone(),
        layer: ConfigLayer::System,
        present: system_present,
    });
    if system_present {
        let value = read_toml(&paths.system)?;
        merge(&mut merged, value);
    }

    // An explicit config path replaces the user file and must exist.
    if let Some(path) = &overrides.config {
        sources.push(ConfigSource {
            path: path.clone(),
            layer: ConfigLayer::Explicit,
            present: config_file_present(path)?,
        });
        let value = read_toml(path)?;
        merge(&mut merged, value);
    } else {
        let user_present = config_file_present(&paths.user)?;
        sources.push(ConfigSource {
            path: paths.user.clone(),
            layer: ConfigLayer::User,
            present: user_present,
        });
        if user_present {
            let value = read_toml(&paths.user)?;
            merge(&mut merged, value);
        }
    }

    // Choose the active profile before touching a profile file, so a name with
    // `..` or a separator can never escape the profiles directory.
    //
    // A `profile` key of the wrong type is a configuration error, not a reason
    // to fall back to `default`: silently replacing it would let a higher layer
    // hide the lower layer's choice.
    match merged.get("profile") {
        None | Some(Value::String(_)) => {}
        Some(_) => {
            return Err(ConfigError::Invalid(
                "profile: must be a string".to_string(),
            ));
        }
    }
    let active_profile = overrides
        .profile
        .clone()
        .or_else(|| {
            std::env::var("OVVC_PROFILE")
                .ok()
                .filter(|name| !name.is_empty())
        })
        .or_else(|| {
            merged
                .get("profile")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| DEFAULT_PROFILE.to_string());
    if !valid_profile_name(&active_profile) {
        return Err(ConfigError::InvalidProfileName(active_profile));
    }

    let mut profile_chain = Vec::new();
    if active_profile == DEFAULT_PROFILE {
        profile_chain.push(DEFAULT_PROFILE.to_string());
    } else {
        let mut profile_values = Vec::new();
        let mut visiting = Vec::new();
        let mut seen = HashSet::new();
        resolve_profile(
            paths,
            &active_profile,
            &mut visiting,
            &mut seen,
            &mut profile_chain,
            &mut profile_values,
            &mut sources,
        )?;
        for value in profile_values {
            merge(&mut merged, value);
        }
    }
    set_key(
        &mut merged,
        &["profile"],
        Value::String(active_profile.clone()),
    );

    // Environment variables sit just below explicit flags. `OVVC_PROFILE` was
    // already consumed above. `OVVC_THEME` is deliberately not used: in
    // ovvc-theme it already names a theme file.
    if let Some(dir) = std::env::var_os("OVVC_DATA_DIR").filter(|value| !value.is_empty()) {
        set_key(&mut merged, &["data_dir"], Value::String(path_string(&dir)));
    }
    if let Some(socket) = std::env::var_os("OVVC_SOCKET").filter(|value| !value.is_empty()) {
        set_key(
            &mut merged,
            &["socket"],
            Value::String(path_string(&socket)),
        );
    }

    // Explicit flags beat everything.
    if let Some(dir) = &overrides.data_dir {
        set_key(
            &mut merged,
            &["data_dir"],
            Value::String(dir.to_string_lossy().into_owned()),
        );
    }
    if let Some(socket) = &overrides.socket {
        set_key(
            &mut merged,
            &["socket"],
            Value::String(socket.to_string_lossy().into_owned()),
        );
    }
    if let Some(theme) = &overrides.theme {
        set_key(
            &mut merged,
            &["client", "theme"],
            Value::String(theme.clone()),
        );
    }

    // Name the most specific file that contributed, so an unknown key or a
    // wrong type points a user at something they can edit.
    let origin = sources
        .iter()
        .rev()
        .find(|source| source.present)
        .map(|source| source.path.clone())
        .unwrap_or_else(|| paths.user.clone());
    let config: Config = merged.try_into().map_err(|source| ConfigError::Parse {
        path: origin,
        source,
    })?;
    config.validate()?;

    Ok(LoadedConfig {
        config,
        defaults,
        sources,
        profile_chain,
    })
}

/// Write a default configuration file, refusing to replace one unless `force`
/// is set. The write goes through a temporary file in the same directory and
/// is then renamed, so a crash never leaves a half-written config.
pub fn init(path: &Path, force: bool) -> Result<PathBuf> {
    if path.exists() && !force {
        return Err(ConfigError::AlreadyExists {
            path: path.to_path_buf(),
        });
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let temp = temporary_path(path)?;
    fs::write(&temp, Config::default_toml()).map_err(|source| ConfigError::Io {
        path: temp.clone(),
        source,
    })?;
    fs::rename(&temp, path).map_err(|source| {
        let _ = fs::remove_file(&temp);
        ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }
    })?;
    Ok(path.to_path_buf())
}

/// Load a profile and, depth first, every profile it extends.
///
/// `chain` ends up base first with the requested profile last, and `values`
/// holds the matching TOML documents with `extends` removed so they can be
/// merged in order.
fn resolve_profile(
    paths: &ConfigPaths,
    name: &str,
    visiting: &mut Vec<String>,
    seen: &mut HashSet<String>,
    chain: &mut Vec<String>,
    values: &mut Vec<Value>,
    sources: &mut Vec<ConfigSource>,
) -> Result<()> {
    if !valid_profile_name(name) {
        return Err(ConfigError::InvalidProfileName(name.to_string()));
    }
    if seen.contains(name) {
        let mut cycle = visiting.clone();
        cycle.push(name.to_string());
        return Err(ConfigError::ProfileCycle(cycle.join(" -> ")));
    }
    if visiting.len() >= MAX_PROFILE_DEPTH {
        let mut chain = visiting.clone();
        chain.push(name.to_string());
        return Err(ConfigError::ProfileTooDeep(
            MAX_PROFILE_DEPTH,
            chain.join(" -> "),
        ));
    }

    let path = paths.profile(name);
    if !config_file_present(&path)? {
        return Err(ConfigError::MissingProfile(name.to_string()));
    }

    let mut value = read_toml(&path)?;
    let parent = value
        .as_table_mut()
        .and_then(|table| table.remove("extends"))
        .map(|parent| match parent {
            Value::String(parent) => Ok(parent),
            _ => Err(ConfigError::Invalid(format!(
                "profiles.{name}.extends: must be a string"
            ))),
        })
        .transpose()?;

    visiting.push(name.to_string());
    seen.insert(name.to_string());
    if let Some(parent) = parent {
        resolve_profile(paths, &parent, visiting, seen, chain, values, sources)?;
    }
    visiting.pop();
    seen.remove(name);

    // Record the source after its parent, so `sources` follows the merge order
    // (base first, child last) and the reverse scan finds the most specific
    // file that contributed.
    sources.push(ConfigSource {
        path: path.clone(),
        layer: ConfigLayer::Profile,
        present: true,
    });

    chain.push(name.to_string());
    values.push(value);
    Ok(())
}

/// Whether a configuration file exists, following symlinks.
///
/// Only a genuinely absent path is treated as "no file". A permission error,
/// an unreadable parent directory or a dangling symlink is reported instead of
/// silently falling back to the built-in defaults. An existing path that is not
/// a regular file is also an error.
fn config_file_present(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_file() {
                Ok(true)
            } else {
                Err(ConfigError::Invalid(format!(
                    "{} exists but is not a regular file",
                    path.display()
                )))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // `metadata` follows symlinks, so a dangling link looks absent.
            // Distinguish the two with `symlink_metadata`: success means the
            // link itself exists and is broken.
            match fs::symlink_metadata(path) {
                Ok(_) => Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source: error,
                }),
                Err(link_error) if link_error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(link_error) => Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source: link_error,
                }),
            }
        }
        Err(error) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source: error,
        }),
    }
}

/// Read a TOML file, naming it in any error.
fn read_toml(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&text).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

/// Deep merge: tables recurse, every other value replaces.
fn merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Table(base), Value::Table(overlay)) => {
            for (key, value) in overlay {
                match base.entry(key) {
                    Entry::Occupied(mut entry) => merge(entry.get_mut(), value),
                    Entry::Vacant(entry) => {
                        entry.insert(value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Set a dotted key, creating intermediate tables as needed.
fn set_key(root: &mut Value, path: &[&str], value: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut current = root;
    for key in parents {
        if !current.is_table() {
            *current = Value::Table(Table::new());
        }
        let table = current.as_table_mut().expect("table was just ensured");
        current = table
            .entry((*key).to_string())
            .or_insert_with(|| Value::Table(Table::new()));
    }
    if !current.is_table() {
        *current = Value::Table(Table::new());
    }
    current
        .as_table_mut()
        .expect("table was just ensured")
        .insert((*last).to_string(), value);
}

/// Render an OS string as a TOML string, replacing any non-UTF-8 bytes.
fn path_string(value: &std::ffi::OsStr) -> String {
    PathBuf::from(value).to_string_lossy().into_owned()
}

/// The temporary file `init` writes before renaming into place.
fn temporary_path(path: &Path) -> Result<PathBuf> {
    let Some(name) = path.file_name() else {
        return Err(ConfigError::Invalid(format!(
            "cannot write a configuration file at {}",
            path.display()
        )));
    };
    Ok(path.with_file_name(format!("{}.tmp", name.to_string_lossy())))
}

/// Flatten a configuration into dotted keys and rendered values.
fn flatten_config(config: &Config) -> BTreeMap<String, String> {
    let mut flat = BTreeMap::new();
    if let Ok(value) = Value::try_from(config) {
        flatten_value("", &value, &mut flat);
    }
    flat
}

fn flatten_value(prefix: &str, value: &Value, flat: &mut BTreeMap<String, String>) {
    match value {
        Value::Table(table) => {
            for (key, child) in table {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_value(&path, child, flat);
            }
        }
        other => {
            flat.insert(prefix.to_string(), render_value(other));
        }
    }
}

fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Integer(number) => number.to_string(),
        Value::Float(number) => number.to_string(),
        Value::Boolean(flag) => flag.to_string(),
        Value::Datetime(datetime) => datetime.to_string(),
        Value::Array(items) => {
            let rendered: Vec<String> = items.iter().map(render_value).collect();
            format!("[{}]", rendered.join(", "))
        }
        Value::Table(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    use super::*;

    /// `set_var` and `remove_var` mutate the process environment, so tests that
    /// use them must not run at the same time.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Sets or removes an environment variable and restores it on drop.
    struct EnvVar {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvVar {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe {
                    std::env::set_var(self.key, value);
                },
                None => unsafe {
                    std::env::remove_var(self.key);
                },
            }
        }
    }

    /// Clear every variable the loader reads so a developer's real environment
    /// cannot change a test result.
    fn clean_env() -> Vec<EnvVar> {
        [
            "OVVC_CONFIG_DIR",
            "OVVC_SYSTEM_CONFIG",
            "OVVC_PROFILE",
            "OVVC_DATA_DIR",
            "OVVC_SOCKET",
        ]
        .into_iter()
        .map(EnvVar::remove)
        .collect()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        config_dir: PathBuf,
        system: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config_dir = dir.path().join("config");
            let system = dir.path().join("system.toml");
            fs::create_dir_all(&config_dir).unwrap();
            Self {
                _dir: dir,
                config_dir,
                system,
            }
        }

        fn paths(&self) -> ConfigPaths {
            ConfigPaths::with_roots(self.config_dir.clone(), self.system.clone())
        }

        fn write_user(&self, text: &str) {
            fs::write(self.config_dir.join("config.toml"), text).unwrap();
        }

        fn write_system(&self, text: &str) {
            fs::write(&self.system, text).unwrap();
        }

        fn write_profile(&self, name: &str, text: &str) {
            let profiles = self.config_dir.join("profiles");
            fs::create_dir_all(&profiles).unwrap();
            fs::write(profiles.join(format!("{name}.toml")), text).unwrap();
        }
    }

    fn load_default(paths: &ConfigPaths) -> LoadedConfig {
        load(paths, Overrides::default()).unwrap()
    }

    #[test]
    fn system_then_user_then_profile_precedence() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_system("[audio]\nframe_ms = 10\n");
        fixture.write_user("[audio]\nframe_ms = 20\n");
        fixture.write_profile("tuned", "[audio]\nframe_ms = 40\n");
        let paths = fixture.paths();

        let loaded = load(
            &paths,
            Overrides {
                profile: Some("tuned".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap();
        assert_eq!(loaded.config.audio.frame_ms, 40);
        assert_eq!(loaded.profile_chain, ["tuned"]);

        let loaded = load_default(&paths);
        assert_eq!(loaded.config.audio.frame_ms, 20);

        fs::remove_file(fixture.config_dir.join("config.toml")).unwrap();
        let loaded = load_default(&paths);
        assert_eq!(loaded.config.audio.frame_ms, 10);
    }

    #[test]
    fn absent_sources_are_recorded() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        let loaded = load_default(&fixture.paths());

        let system = loaded
            .sources
            .iter()
            .find(|source| source.layer == ConfigLayer::System)
            .unwrap();
        assert!(!system.present);
        let user = loaded
            .sources
            .iter()
            .find(|source| source.layer == ConfigLayer::User)
            .unwrap();
        assert!(!user.present);
        assert_eq!(loaded.config, Config::default());
    }

    #[test]
    fn overrides_and_environment_beat_files() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_user(
            "data_dir = \"/from/file\"\n\
             socket = \"/from/file.sock\"\n\
             [client]\n\
             theme = \"file\"\n",
        );
        let paths = fixture.paths();
        let _data_dir = EnvVar::set("OVVC_DATA_DIR", "/from/env");
        let _socket = EnvVar::set("OVVC_SOCKET", "/from/env.sock");

        let loaded = load(
            &paths,
            Overrides {
                data_dir: Some(PathBuf::from("/from/cli")),
                theme: Some("cli".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap();
        assert_eq!(loaded.config.data_dir, Some(PathBuf::from("/from/cli")));
        assert_eq!(loaded.config.socket, Some(PathBuf::from("/from/env.sock")));
        assert_eq!(loaded.config.client.theme.as_deref(), Some("cli"));

        let loaded = load_default(&paths);
        assert_eq!(loaded.config.data_dir, Some(PathBuf::from("/from/env")));
        assert_eq!(loaded.config.client.theme.as_deref(), Some("file"));
    }

    #[test]
    fn environment_profile_beats_the_file_and_flags_beat_both() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_user("profile = \"default\"\n");
        fixture.write_profile("envprofile", "[audio]\nframe_ms = 10\n");
        fixture.write_profile("cli", "[audio]\nframe_ms = 40\n");
        let paths = fixture.paths();
        let _profile = EnvVar::set("OVVC_PROFILE", "envprofile");

        let loaded = load_default(&paths);
        assert_eq!(loaded.config.profile, "envprofile");
        assert_eq!(loaded.config.audio.frame_ms, 10);

        let loaded = load(
            &paths,
            Overrides {
                profile: Some("cli".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap();
        assert_eq!(loaded.config.profile, "cli");
        assert_eq!(loaded.config.audio.frame_ms, 40);
    }

    #[test]
    fn a_non_string_profile_is_an_error_instead_of_default() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_system("profile = \"work\"\n");
        fixture.write_profile("work", "[audio]\nframe_ms = 10\n");
        fixture.write_user("profile = 0\n");

        let error = load(&fixture.paths(), Overrides::default()).unwrap_err();
        match error {
            ConfigError::Invalid(message) => assert!(message.contains("profile"), "{message}"),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn an_extends_chain_deeper_than_the_cap_is_an_error_not_a_stack_overflow() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        let depth = MAX_PROFILE_DEPTH + 4;
        for index in 0..depth {
            let name = format!("p{index:03}");
            let text = if index + 1 < depth {
                format!("extends = \"p{:03}\"\n", index + 1)
            } else {
                "[audio]\nframe_ms = 20\n".to_string()
            };
            fixture.write_profile(&name, &text);
        }

        let error = load(
            &fixture.paths(),
            Overrides {
                profile: Some("p000".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        match error {
            ConfigError::ProfileTooDeep(limit, chain) => {
                assert_eq!(limit, MAX_PROFILE_DEPTH);
                assert!(chain.contains("p000"), "{chain}");
            }
            other => panic!("expected ProfileTooDeep, got {other:?}"),
        }
    }

    #[test]
    fn a_parse_error_names_the_child_profile_that_set_the_key() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_profile("base", "[audio]\nframe_ms = 20\n");
        fixture.write_profile("child", "extends = \"base\"\n[audio]\nframe_size = 20\n");

        let error = load(
            &fixture.paths(),
            Overrides {
                profile: Some("child".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        match error {
            ConfigError::Parse { path, .. } => {
                assert_eq!(path, fixture.config_dir.join("profiles").join("child.toml"))
            }
            other => panic!("expected Parse naming the child profile, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlinked_config_is_reported_not_ignored() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        let link = fixture.config_dir.join("config.toml");
        std::os::unix::fs::symlink(fixture.config_dir.join("absent.toml"), &link).unwrap();

        let error = load(&fixture.paths(), Overrides::default()).unwrap_err();
        match error {
            ConfigError::Io { path, .. } => assert_eq!(path, link),
            other => panic!("expected Io for a dangling symlink, got {other:?}"),
        }
    }

    #[test]
    fn a_profile_extends_a_base_and_the_child_wins() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_profile(
            "base",
            "[client]\ntheme = \"base\"\n[audio]\nframe_ms = 10\n",
        );
        fixture.write_profile("child", "extends = \"base\"\n[audio]\nframe_ms = 40\n");
        let paths = fixture.paths();

        let loaded = load(
            &paths,
            Overrides {
                profile: Some("child".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap();
        assert_eq!(loaded.profile_chain, ["base", "child"]);
        assert_eq!(loaded.config.audio.frame_ms, 40);
        assert_eq!(loaded.config.client.theme.as_deref(), Some("base"));
        assert!(loaded.profile_chain.len() == 2);
        let profile_sources: Vec<_> = loaded
            .sources
            .iter()
            .filter(|source| source.layer == ConfigLayer::Profile)
            .collect();
        assert_eq!(profile_sources.len(), 2);
    }

    #[test]
    fn a_two_profile_cycle_is_reported_with_its_chain() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_profile("a", "extends = \"b\"\n");
        fixture.write_profile("b", "extends = \"a\"\n");
        let paths = fixture.paths();

        let error = load(
            &paths,
            Overrides {
                profile: Some("a".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        match error {
            ConfigError::ProfileCycle(chain) => {
                assert!(chain.contains('a'), "{chain}");
                assert!(chain.contains('b'), "{chain}");
            }
            other => panic!("expected ProfileCycle, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_non_default_profile_is_an_error() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        let paths = fixture.paths();

        let error = load(
            &paths,
            Overrides {
                profile: Some("does-not-exist".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        match error {
            ConfigError::MissingProfile(name) => assert_eq!(name, "does-not-exist"),
            other => panic!("expected MissingProfile, got {other:?}"),
        }
    }

    #[test]
    fn unknown_keys_are_parse_errors_and_bad_values_are_invalid() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write_user("[audio]\nframe_size = 20\n");
        let error = load(&paths, Overrides::default()).unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }), "{error:?}");

        fixture.write_user("[audio]\nframe_ms = 25\n");
        let error = load(&paths, Overrides::default()).unwrap_err();
        match error {
            ConfigError::Invalid(message) => assert!(message.contains("audio.frame_ms")),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn an_explicit_config_file_must_exist() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        let missing = fixture.config_dir.join("missing.toml");

        let error = load(
            &fixture.paths(),
            Overrides {
                config: Some(missing.clone()),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        match error {
            ConfigError::Io { path, .. } => assert_eq!(path, missing),
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn traversal_profile_names_are_rejected_before_any_file_access() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        let paths = fixture.paths();

        for name in ["..", "../escape", "nested/profile"] {
            let error = load(
                &paths,
                Overrides {
                    profile: Some(name.to_string()),
                    ..Overrides::default()
                },
            )
            .unwrap_err();
            match error {
                ConfigError::InvalidProfileName(reported) => assert_eq!(reported, name),
                other => panic!("expected InvalidProfileName for {name:?}, got {other:?}"),
            }
        }

        // The same rule applies to a profile's `extends` target.
        fixture.write_profile("child", "extends = \"../escape\"\n");
        let error = load(
            &paths,
            Overrides {
                profile: Some("child".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, ConfigError::InvalidProfileName(_)),
            "{error:?}"
        );
    }

    #[test]
    fn diff_lists_only_overridden_keys_and_their_effective_values() {
        let _lock = env_lock();
        let _env = clean_env();
        let fixture = Fixture::new();
        fixture.write_user("[audio]\nframe_ms = 40\n[client]\ntheme = \"dark\"\n");
        fixture.write_profile("quiet", "[client]\ntheme = \"quiet\"\n");
        let paths = fixture.paths();

        let loaded = load(
            &paths,
            Overrides {
                profile: Some("quiet".to_string()),
                ..Overrides::default()
            },
        )
        .unwrap();
        let diff = loaded.diff();

        assert_eq!(diff.get("audio.frame_ms").map(String::as_str), Some("40"));
        assert_eq!(diff.get("client.theme").map(String::as_str), Some("quiet"));
        assert_eq!(diff.get("profile").map(String::as_str), Some("quiet"));
        assert!(!diff.contains_key("audio.engine"));
        assert!(!diff.contains_key("video.codecs"));
        assert_eq!(diff.len(), 3);
    }

    #[test]
    fn init_writes_a_loadable_file_and_refuses_to_overwrite() {
        let _lock = env_lock();
        let _env = clean_env();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("config.toml");

        let written = init(&target, false).unwrap();
        assert_eq!(written, target);
        assert!(target.is_file());

        let paths =
            ConfigPaths::with_roots(dir.path().join("nested"), dir.path().join("system.toml"));
        let loaded = load_default(&paths);
        assert_eq!(loaded.config, Config::default());

        let error = init(&target, false).unwrap_err();
        assert!(
            matches!(error, ConfigError::AlreadyExists { .. }),
            "{error:?}"
        );

        assert_eq!(init(&target, true).unwrap(), target);
    }

    #[test]
    fn config_paths_profile_joins_under_the_profiles_directory() {
        let paths = ConfigPaths::with_roots(
            PathBuf::from("/tmp/ovvc-test"),
            PathBuf::from("/etc/ovvc/config.toml"),
        );
        assert_eq!(
            paths.profile("work"),
            PathBuf::from("/tmp/ovvc-test/profiles/work.toml")
        );
        assert_eq!(paths.user, PathBuf::from("/tmp/ovvc-test/config.toml"));
        assert_eq!(paths.system, PathBuf::from("/etc/ovvc/config.toml"));
    }

    #[test]
    fn discover_honours_the_environment() {
        let _lock = env_lock();
        let _env = clean_env();
        let _config_dir = EnvVar::set("OVVC_CONFIG_DIR", "/tmp/ovvc-discover");
        let _system = EnvVar::set("OVVC_SYSTEM_CONFIG", "/tmp/ovvc-system.toml");

        let paths = ConfigPaths::discover().unwrap();
        assert_eq!(paths.user, PathBuf::from("/tmp/ovvc-discover/config.toml"));
        assert_eq!(paths.profiles, PathBuf::from("/tmp/ovvc-discover/profiles"));
        assert_eq!(paths.system, PathBuf::from("/tmp/ovvc-system.toml"));
    }
}
