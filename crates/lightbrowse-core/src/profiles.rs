//! Named Chrome profiles — a registry from short names to profile dirs.
//!
//! `--profile <path>` stays a raw directory for scripts that manage their
//! own layout. Named profiles exist so agents can be pointed at a
//! designated, low-value profile by name (`--profile-name agent1`) instead
//! of ever touching the owner's main browser profile:
//!
//! ```text
//! lightbrowse profile create agent1     # once, by the owner
//! lightbrowse profile list
//! lightbrowse profile health agent1
//! lightbrowse serve --profile-name agent1
//! ```
//!
//! Rules enforced here:
//! - Names match `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$` — no dots, separators
//!   or traversal, so a name can never escape the profiles root.
//! - Resolving an unknown name is a hard error. It must NEVER fall back to
//!   a temp profile: a typo silently losing a login is worse than failing.
//! - The registry lives at `<root>/profiles.json` (0600); profile dirs and
//!   the root are created `0700` on unix (they hold real cookies).
//! - Health is metadata only (exists/size/cookies-file/lock/last-used). It
//!   never spawns a browser and never claims a profile is "logged in" —
//!   that probe is deliberately not part of this lite version.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Validate a profile name. Returns Err with a human reason on bad input.
pub fn validate_name(name: &str) -> Result<(), String> {
    let err = |why: &str| {
        Err(format!(
            "invalid profile name '{name}': {why} \
             (expected ^[A-Za-z0-9][A-Za-z0-9_-]{{0,63}}$)"
        ))
    };
    if name.is_empty() {
        return err("must not be empty");
    }
    if name.len() > 64 {
        return err("must be at most 64 characters");
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return err("must start with a letter or digit"),
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return err("only letters, digits, '_' and '-' are allowed (no '.', '/', '\\' or spaces)");
    }
    Ok(())
}

/// Profiles root: `$LIGHTBROWSE_PROFILES_DIR`, else
/// `<config>/lightbrowse/profiles` (same base dir as the credential vault).
pub fn profiles_root() -> PathBuf {
    if let Ok(d) = std::env::var("LIGHTBROWSE_PROFILES_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    crate::vault::dirs_config_dir()
        .join("lightbrowse")
        .join("profiles")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileEntry {
    pub path: PathBuf,
    pub created_at: i64,
    pub last_used_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegistryDoc {
    version: u32,
    profiles: BTreeMap<String, ProfileEntry>,
}

impl Default for RegistryDoc {
    fn default() -> Self {
        Self {
            version: 1,
            profiles: BTreeMap::new(),
        }
    }
}

/// One registered profile (list output).
#[derive(Debug, Clone, Serialize)]
pub struct ProfileMeta {
    pub name: String,
    pub path: PathBuf,
    pub created_at: i64,
    pub last_used_at: i64,
    /// The Chrome user-data dir still exists on disk.
    pub exists: bool,
}

/// Metadata-only health snapshot. `has_cookies` means a Cookies store file
/// is present — it does NOT prove any particular login is alive.
#[derive(Debug, Clone, Serialize)]
pub struct ProfileHealth {
    pub name: String,
    pub path: PathBuf,
    pub exists: bool,
    pub created_at: i64,
    pub last_used_at: i64,
    pub size_bytes: Option<u64>,
    pub has_cookies: bool,
    pub singleton_lock: bool,
}

/// The name → path registry, backed by `<root>/profiles.json`.
pub struct ProfileRegistry {
    root: PathBuf,
}

impl ProfileRegistry {
    /// Registry at the default root ([`profiles_root`]).
    pub fn open_default() -> Result<Self, String> {
        Ok(Self {
            root: profiles_root(),
        })
    }

    /// Registry at an explicit root (tests, custom layouts).
    pub fn open_at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn registry_path(&self) -> PathBuf {
        self.root.join("profiles.json")
    }

    fn load(&self) -> Result<RegistryDoc, String> {
        let path = self.registry_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| {
                format!(
                    "profile registry {} is corrupt ({e}) — fix or remove it; refusing to guess",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RegistryDoc::default()),
            Err(e) => Err(format!("reading profile registry {}: {e}", path.display())),
        }
    }

    fn save(&self, doc: &RegistryDoc) -> Result<(), String> {
        std::fs::create_dir_all(&self.root)
            .map_err(|e| format!("creating profiles root {}: {e}", self.root.display()))?;
        set_private_dir(&self.root);
        let path = self.registry_path();
        let tmp = self.root.join("profiles.json.tmp");
        let text = serde_json::to_string_pretty(doc).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("writing profile registry: {e}"))?;
        set_private_file(&tmp);
        std::fs::rename(&tmp, &path).map_err(|e| format!("writing profile registry: {e}"))?;
        set_private_file(&path);
        Ok(())
    }

    /// Create (or fetch) a named profile: makes `<root>/<name>` (0700) and
    /// registers it. Idempotent for the same name. Returns the metadata and
    /// whether the entry already existed.
    pub fn create(&self, name: &str) -> Result<(ProfileMeta, bool), String> {
        validate_name(name)?;
        let mut doc = self.load()?;
        if let Some(e) = doc.profiles.get(name) {
            let meta = ProfileMeta {
                name: name.to_string(),
                path: e.path.clone(),
                created_at: e.created_at,
                last_used_at: e.last_used_at,
                exists: e.path.is_dir(),
            };
            return Ok((meta, true));
        }
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("creating profile dir {}: {e}", dir.display()))?;
        set_private_dir(&dir);
        let now = now_secs();
        let entry = ProfileEntry {
            path: dir,
            created_at: now,
            last_used_at: now,
        };
        doc.profiles.insert(name.to_string(), entry.clone());
        self.save(&doc)?;
        Ok((
            ProfileMeta {
                name: name.to_string(),
                path: entry.path,
                created_at: entry.created_at,
                last_used_at: entry.last_used_at,
                exists: true,
            },
            false,
        ))
    }

    /// Resolve a name to its profile dir for `--profile-name` launches.
    /// Unknown names and missing dirs are hard errors — never a temp
    /// profile fallback.
    pub fn resolve(&self, name: &str) -> Result<PathBuf, String> {
        validate_name(name)?;
        let doc = self.load()?;
        match doc.profiles.get(name) {
            Some(e) if e.path.is_dir() => Ok(e.path.clone()),
            Some(e) => Err(format!(
                "profile '{name}' is registered at {} but that directory is missing — \
                 recreate it with `lightbrowse profile create {name}` after checking the path",
                e.path.display()
            )),
            None => Err(format!(
                "unknown profile '{name}' — create it first with `lightbrowse profile create {name}` \
                 (see `lightbrowse profile list`)"
            )),
        }
    }

    /// Record a launch: bump `last_used_at` for a registered name.
    pub fn touch(&self, name: &str) -> Result<(), String> {
        let mut doc = self.load()?;
        match doc.profiles.get_mut(name) {
            Some(e) => {
                e.last_used_at = now_secs();
                self.save(&doc)
            }
            None => Err(format!("unknown profile '{name}'")),
        }
    }

    /// All registered profiles, sorted by name.
    pub fn list(&self) -> Result<Vec<ProfileMeta>, String> {
        let doc = self.load()?;
        Ok(doc
            .profiles
            .into_iter()
            .map(|(name, e)| ProfileMeta {
                exists: e.path.is_dir(),
                name,
                path: e.path,
                created_at: e.created_at,
                last_used_at: e.last_used_at,
            })
            .collect())
    }

    /// Metadata-only health: no browser is spawned.
    pub fn health(&self, name: &str) -> Result<ProfileHealth, String> {
        validate_name(name)?;
        let doc = self.load()?;
        let e = doc
            .profiles
            .get(name)
            .ok_or_else(|| format!("unknown profile '{name}'"))?;
        let exists = e.path.is_dir();
        Ok(ProfileHealth {
            name: name.to_string(),
            path: e.path.clone(),
            exists,
            created_at: e.created_at,
            last_used_at: e.last_used_at,
            size_bytes: if exists {
                Some(dir_size_capped(&e.path, 50_000))
            } else {
                None
            },
            has_cookies: e.path.join("Default/Cookies").is_file()
                || e.path.join("Cookies").is_file(),
            singleton_lock: e.path.join("SingletonLock").exists(),
        })
    }
}

/// Guard for runbook replay: a runbook bound to profile A may only run
/// under profile A. Unbound (legacy) runbooks run anywhere.
pub fn ensure_binding(stored: Option<&str>, current: Option<&str>) -> Result<(), String> {
    match (stored, current) {
        (Some(bind), cur) if Some(bind) != cur => Err(format!(
            "runbook is bound to profile '{bind}' but this process uses profile '{}' — \
             relaunch with --profile-name {bind} (bindings protect the owner's main profile \
             from agent replay under the wrong identity)",
            cur.unwrap_or("<none: raw --profile or temp>")
        )),
        _ => Ok(()),
    }
}

fn dir_size_capped(root: &Path, cap_entries: usize) -> u64 {
    let mut total: u64 = 0;
    let mut seen: usize = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.filter_map(|e| e.ok()) {
            if seen >= cap_entries {
                return total;
            }
            seen += 1;
            let path = entry.path();
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                stack.push(path);
            } else {
                total += md.len();
            }
        }
    }
    total
}

#[cfg(unix)]
fn set_private_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) {}

#[cfg(unix)]
fn set_private_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private_file(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_registry() -> (ProfileRegistry, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "lb-profiles-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        (ProfileRegistry::open_at(root.clone()), root)
    }

    #[test]
    fn validate_name_accepts_and_rejects() {
        for ok in ["a", "agent1", "Agent-1_x", "Z9"] {
            assert!(validate_name(ok).is_ok(), "should accept {ok:?}");
        }
        assert!(
            validate_name(&"a".repeat(64)).is_ok(),
            "64 chars is the max"
        );
        let long = "a".repeat(65);
        let bad: Vec<&str> = vec![
            "", "..", "../evil", "a/b", "a\\b", ".hidden", "-lead", "_lead", "a b", "a.b", "a*b",
            "é", &long,
        ];
        for name in bad {
            // Fuzz-style table (Elon gate #1c): every hostile shape is rejected.
            assert!(validate_name(name).is_err(), "should reject {name:?}");
        }
    }

    #[test]
    fn create_list_resolve_touch_health() {
        let (reg, root) = test_registry();
        let (meta, existed) = reg.create("agent1").unwrap();
        assert!(!existed);
        assert!(meta.path.is_dir());
        assert_eq!(meta.path, root.join("agent1"));

        // Idempotent re-create reports the existing entry.
        let (_, existed2) = reg.create("agent1").unwrap();
        assert!(existed2);

        // Resolve works for registered names only — a typo is a hard error,
        // never a silent temp-profile fallback.
        assert_eq!(reg.resolve("agent1").unwrap(), root.join("agent1"));
        assert!(reg.resolve("agent2").is_err());
        assert!(reg.resolve("../evil").is_err());

        let list = reg.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "agent1");
        assert!(list[0].exists);

        // Health is metadata-only and honest about what it cannot prove.
        std::fs::create_dir_all(meta.path.join("Default")).unwrap();
        std::fs::write(meta.path.join("Default/Cookies"), b"x").unwrap();
        let h = reg.health("agent1").unwrap();
        assert!(h.exists);
        assert!(h.has_cookies);
        assert!(!h.singleton_lock);
        assert!(h.size_bytes.unwrap() >= 1);
        assert!(reg.health("nope").is_err());

        let before = reg.list().unwrap()[0].last_used_at;
        std::thread::sleep(std::time::Duration::from_millis(1100));
        reg.touch("agent1").unwrap();
        let after = reg.list().unwrap()[0].last_used_at;
        assert!(
            after > before,
            "touch must bump last_used_at ({before} -> {after})"
        );
        assert!(reg.touch("ghost").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&meta.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "profile dir must be 0700");
            let reg_mode = std::fs::metadata(root.join("profiles.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(reg_mode, 0o600, "registry must be 0600");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_missing_dir_is_hard_error() {
        let (reg, root) = test_registry();
        let (meta, _) = reg.create("gone").unwrap();
        std::fs::remove_dir_all(&meta.path).unwrap();
        let err = reg.resolve("gone").unwrap_err();
        assert!(err.contains("missing"), "got: {err}");
        let h = reg.health("gone").unwrap();
        assert!(!h.exists);
        assert_eq!(h.size_bytes, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn binding_guard() {
        // Bound runbook under the same profile: ok. Legacy unbound: ok anywhere.
        assert!(ensure_binding(Some("agent1"), Some("agent1")).is_ok());
        assert!(ensure_binding(None, Some("agent1")).is_ok());
        assert!(ensure_binding(None, None).is_ok());
        // Wrong profile (or none) under a bound runbook: hard error.
        assert!(ensure_binding(Some("agent1"), Some("other")).is_err());
        assert!(ensure_binding(Some("agent1"), None).is_err());
    }
}
