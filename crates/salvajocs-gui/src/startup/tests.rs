use std::path::Path;
use std::sync::Arc;

use salvajocs_core::manifest::fetch::{FetchError, Freshness};
use salvajocs_core::secret::SecretError;

use super::*;
use crate::env::{MemorySecrets, SecretStore};
use salvajocs_core::config::RepoOption;

fn env(secrets: Arc<dyn SecretStore>) -> Env {
    fn offline(_: &Path) -> Result<Freshness, FetchError> {
        Ok(Freshness::NotModified)
    }
    Env {
        config_dir: "config".into(),
        cache_dir: "cache".into(),
        secrets,
        refresh_manifest: offline,
        environment: None,
        wineserver_running: salvajocs_core::prefix::wineserver_running,
        check_update: None,
        installed_by_installer: || false,
        run_installer: |_| panic!("tests never start an installer"),
        appimage: None,
        restart_appimage: |_| panic!("tests never restart the app"),
        rclone_remotes: || Err(std::io::ErrorKind::NotFound.into()),
        pick_folder: Arc::new(|| None),
        open_folder: Arc::new(|_| Ok(())),
        bytes_sent: Default::default,
    }
}

fn config(password: PasswordMode) -> AppConfig {
    let mut config = AppConfig::new("opendal:s3".to_string(), password);
    config.repository_options = vec![
        RepoOption::new("access_key".to_string(), None, true),
        RepoOption::new("secret_key".to_string(), None, true),
    ];
    config
}

#[test]
fn resolve_asks_only_for_what_the_keyring_lacks() {
    let secrets = Arc::new(MemorySecrets::new());
    let config = config(PasswordMode::Keyring);
    let scope = config.secret_scope();
    secrets.set(&scope, &SecretKey::Password, "pw").unwrap();
    secrets
        .set(&scope, &SecretKey::Option("access_key".into()), "ak")
        .unwrap();

    let resolved = resolve(&env(secrets), &config);

    assert_eq!(
        resolved.missing,
        [SecretKey::Option("secret_key".to_string())]
    );
    assert_eq!(resolved.found.password, "pw");
    assert_eq!(resolved.found.options["access_key"], "ak");
}

#[test]
fn resolve_marks_options_found_in_the_keyring_as_remembered() {
    let secrets = Arc::new(MemorySecrets::new());
    let config = config(PasswordMode::None);
    let env = env(secrets.clone());
    assert!(!resolve(&env, &config).found.options_remembered);

    secrets
        .set(
            &config.secret_scope(),
            &SecretKey::Option("access_key".into()),
            "ak",
        )
        .unwrap();
    assert!(resolve(&env, &config).found.options_remembered);
}

/// A keyring that cannot be read, such as a locked one.
struct Unreadable;

impl SecretStore for Unreadable {
    fn get(&self, _: &str, _: &SecretKey) -> Result<Option<String>, SecretError> {
        // Any error will do: the variant does not matter to `resolve`.
        Err(SecretError::TooLong)
    }

    fn set(&self, _: &str, _: &SecretKey, _: &str) -> Result<(), SecretError> {
        Err(SecretError::TooLong)
    }

    fn delete(&self, _: &str, _: &SecretKey) -> Result<(), SecretError> {
        Err(SecretError::TooLong)
    }
}

#[test]
fn resolve_counts_an_unreadable_option_as_remembered() {
    let resolved = resolve(&env(Arc::new(Unreadable)), &config(PasswordMode::None));
    assert!(resolved.found.options_remembered);
    assert_eq!(resolved.missing.len(), 2, "both options are asked for");
}

#[test]
fn resolve_always_asks_for_an_ask_mode_password() {
    let resolved = resolve(
        &env(Arc::new(MemorySecrets::new())),
        &config(PasswordMode::Ask),
    );
    assert_eq!(resolved.missing[0], SecretKey::Password);
}

#[test]
fn resolve_asks_for_nothing_without_password_or_secret_options() {
    let mut config = config(PasswordMode::None);
    config.repository_options.clear();
    let resolved = resolve(&env(Arc::new(MemorySecrets::new())), &config);
    assert!(resolved.missing.is_empty());
}

#[test]
fn answers_fill_the_credentials() {
    let mut credentials = Credentials::default();
    credentials.answer(vec![
        (SecretKey::Password, "pw".to_string()),
        (SecretKey::Option("k".to_string()), "v".to_string()),
    ]);
    assert_eq!(credentials.password, "pw");
    assert_eq!(credentials.options["k"], "v");
}

#[test]
fn a_failed_download_keeps_the_error_and_the_empty_cache() {
    fn offline(_: &Path) -> Result<Freshness, FetchError> {
        Err(FetchError::Io(std::io::Error::other("no network")))
    }
    let tmp = tempfile::tempdir().unwrap();

    let load = load_manifest(tmp.path(), offline);

    assert!(load.manifest.is_none());
    assert!(load.error.is_some());
}

#[test]
fn a_cached_manifest_survives_a_failed_download() {
    fn offline(_: &Path) -> Result<Freshness, FetchError> {
        Err(FetchError::Io(std::io::Error::other("no network")))
    }
    let tmp = tempfile::tempdir().unwrap();
    let json = salvajocs_core::manifest::to_json(&Manifest::default()).unwrap();
    std::fs::write(
        tmp.path().join(salvajocs_core::manifest::fetch::JSON_FILE),
        json,
    )
    .unwrap();

    let load = load_manifest(tmp.path(), offline);

    assert!(load.manifest.is_some());
    assert!(load.error.is_some(), "the failure still reaches the banner");
}

/// A config whose REST URL had a password, as loaded and moved out, and the scope it had.
fn legacy_rest(password: PasswordMode) -> (AppConfig, String) {
    let mut config = AppConfig::new("rest:https://user:hunter2@host/".to_string(), password);
    let old_scope = config.take_rest_password().unwrap();
    (config, old_scope)
}

#[test]
fn the_legacy_rest_password_is_stored_and_the_old_scope_emptied() {
    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecrets::new());
    let mut env = env(secrets.clone());
    env.config_dir = tmp.path().to_path_buf();
    let (config, old_scope) = legacy_rest(PasswordMode::Keyring);
    assert!(old_scope.contains("hunter2"));
    secrets
        .set(&old_scope, &SecretKey::Password, "repo-pw")
        .unwrap();

    assert!(move_legacy_rest_password(&env, &config, &old_scope));

    let scope = config.secret_scope();
    assert!(!scope.contains("hunter2"));
    let rest = SecretKey::Option("rest-password".to_string());
    assert_eq!(
        secrets.get(&scope, &rest).unwrap().as_deref(),
        Some("hunter2")
    );
    assert_eq!(
        secrets
            .get(&scope, &SecretKey::Password)
            .unwrap()
            .as_deref(),
        Some("repo-pw")
    );
    assert_eq!(secrets.get(&old_scope, &SecretKey::Password).unwrap(), None);
    assert!(
        !tmp.path().join("pending-selection.json").exists(),
        "nothing pending, nothing written"
    );

    let resolved = resolve(&env, &config);
    assert!(resolved.missing.is_empty());
    assert_eq!(resolved.found.options["rest-password"], "hunter2");
}

#[test]
fn the_legacy_rest_password_is_used_this_session_when_the_keyring_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let (config, old_scope) = legacy_rest(PasswordMode::None);
    let mut env = env(Arc::new(Unreadable));
    env.config_dir = tmp.path().to_path_buf();
    assert!(
        !move_legacy_rest_password(&env, &config, &old_scope),
        "not stored, so the config file must keep it"
    );

    let resolved = resolve(&env, &config);
    assert!(resolved.missing.is_empty());
    assert_eq!(resolved.found.options["rest-password"], "hunter2");
}

/// A keyring that reads and deletes but refuses every write, as one that is full does.
struct WriteRefused(MemorySecrets);

impl SecretStore for WriteRefused {
    fn get(&self, scope: &str, key: &SecretKey) -> Result<Option<String>, SecretError> {
        self.0.get(scope, key)
    }

    fn set(&self, _: &str, _: &SecretKey, _: &str) -> Result<(), SecretError> {
        Err(SecretError::TooLong)
    }

    fn delete(&self, scope: &str, key: &SecretKey) -> Result<(), SecretError> {
        self.0.delete(scope, key)
    }
}

#[test]
fn an_old_entry_survives_when_its_copy_cannot_be_stored() {
    let tmp = tempfile::tempdir().unwrap();
    let (config, old_scope) = legacy_rest(PasswordMode::Keyring);
    let store = MemorySecrets::new();
    store
        .set(&old_scope, &SecretKey::Password, "repo-pw")
        .unwrap();
    let store = Arc::new(WriteRefused(store));
    let mut env = env(store.clone());
    env.config_dir = tmp.path().to_path_buf();

    assert!(!move_legacy_rest_password(&env, &config, &old_scope));

    let kept = store.get(&old_scope, &SecretKey::Password).unwrap();
    assert_eq!(kept.as_deref(), Some("repo-pw"));
}

#[test]
fn pending_changes_follow_the_legacy_rest_scope() {
    use salvajocs_core::selection::Change;

    let tmp = tempfile::tempdir().unwrap();
    let mut env = env(Arc::new(MemorySecrets::new()));
    env.config_dir = tmp.path().to_path_buf();
    let (config, old_scope) = legacy_rest(PasswordMode::None);
    let mut pending = Pending::default();
    pending
        .repositories
        .entry(old_scope.clone())
        .or_default()
        .insert("Game".to_string(), vec![Change::Skip(true)]);
    pending.save(tmp.path()).unwrap();

    move_legacy_rest_password(&env, &config, &old_scope);

    let saved = Pending::load(tmp.path()).unwrap();
    assert_eq!(
        saved.repositories.keys().collect::<Vec<_>>(),
        [&config.secret_scope()]
    );
    let file = std::fs::read_to_string(tmp.path().join("pending-selection.json")).unwrap();
    assert!(!file.contains("hunter2"));
}
