//! What every headless test of the window needs: an app on temp directories with a fake
//! keyring and manifest download, a harness, and a way to wait for worker threads.

// Each test binary compiles this separately, so a helper only some of them use reads as dead
// code in the rest.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::accesskit::Role;
use eframe::egui::{self, Key, Modifiers, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{AccessKitNode, NodeT, Queryable, by};
use salvajocs_core::config::{AppConfig, PasswordMode};
use salvajocs_core::manifest::fetch::{FetchError, Freshness};
use salvajocs_core::scan::Environment;
use salvajocs_core::secret::{SecretError, SecretKey};
use salvajocs_core::storage::{Compression, RepoLocation, Storage};
use salvajocs_gui::env::SecretStore;
use salvajocs_gui::tabs::Tab;
use salvajocs_gui::{App, Env};
use tempfile::TempDir;

/// A keyring that keeps secrets in memory.
#[derive(Default)]
pub struct MemorySecrets(Mutex<Vec<(String, SecretKey, String)>>);

impl MemorySecrets {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecrets {
    fn get(&self, scope: &str, key: &SecretKey) -> Result<Option<String>, SecretError> {
        let entries = self.0.lock().unwrap();
        Ok(entries
            .iter()
            .find(|(s, k, _)| s == scope && k == key)
            .map(|(_, _, value)| value.clone()))
    }

    fn set(&self, scope: &str, key: &SecretKey, value: &str) -> Result<(), SecretError> {
        self.delete(scope, key)?;
        let mut entries = self.0.lock().unwrap();
        entries.push((scope.to_string(), key.clone(), value.to_string()));
        Ok(())
    }

    fn delete(&self, scope: &str, key: &SecretKey) -> Result<(), SecretError> {
        let mut entries = self.0.lock().unwrap();
        entries.retain(|(s, k, _)| !(s == scope && k == key));
        Ok(())
    }
}

/// A manifest download that never touches the network.
fn offline(_cache_dir: &Path) -> Result<Freshness, FetchError> {
    Ok(Freshness::NotModified)
}

/// An environment inside `tmp` with an empty fake keyring.
pub fn env(tmp: &TempDir) -> Env {
    env_with(tmp, Arc::new(MemorySecrets::new()))
}

/// An environment inside `tmp` using `secrets`.
pub fn env_with(tmp: &TempDir, secrets: Arc<dyn SecretStore>) -> Env {
    Env {
        config_dir: tmp.path().join("config"),
        cache_dir: tmp.path().join("cache"),
        secrets,
        refresh_manifest: offline,
        // A machine with nothing on it, so no test reads the real one.
        environment: Some(Environment::default()),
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

/// Makes the folder picker of `env` return `path`, as if the user chose it.
pub fn pick(env: &mut Env, path: PathBuf) {
    env.pick_folder = Arc::new(move || Some(path.clone()));
}

/// Makes `env` record the folders it is asked to open instead of opening them.
pub fn record_opened(env: &mut Env) -> Arc<Mutex<Vec<PathBuf>>> {
    let opened = Arc::new(Mutex::new(Vec::new()));
    let record = opened.clone();
    env.open_folder = Arc::new(move |path| {
        record.lock().unwrap().push(path.to_path_buf());
        Ok(())
    });
    opened
}

/// Where the tests keep their repository.
pub fn repo_dir(tmp: &TempDir) -> String {
    tmp.path().join("repo").to_str().unwrap().to_string()
}

/// Saves `config` as the app's config file.
pub fn save_config(env: &Env, config: &AppConfig) {
    config.save(&env.config_dir).unwrap();
}

/// A config for a local repository without a password.
pub fn local_config(repository: &str) -> AppConfig {
    AppConfig::new(repository.to_string(), PasswordMode::None)
}

/// Creates an empty repository without a password at `repository`.
pub fn init_repo(repository: &str) {
    init_repo_with(repository, "", Compression::Default);
}

/// Creates an empty repository at `repository`.
pub fn init_repo_with(repository: &str, password: &str, compression: Compression) {
    let location = RepoLocation::new(repository.to_string(), Default::default());
    Storage::init(&location, password, compression).unwrap();
}

/// A REST repository location on a local server that answers every request with 401, as a
/// server does when the login changed.
pub fn refusing_rest_repo() -> String {
    format!("rest:{}", refusing_server())
}

/// The URL of a local server that answers every request with 401, as a server does when the
/// login changed.
pub fn refusing_server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            use std::io::{Read, Write};
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    format!("http://127.0.0.1:{port}/")
}

/// Where the tests keep a second repository.
pub fn other_repo_dir(tmp: &TempDir) -> String {
    tmp.path().join("other").to_str().unwrap().to_string()
}

/// Presses and releases the primary button at `pos`, which may be over no widget.
pub fn click_at(harness: &mut Harness<'static, App>, pos: egui::Pos2) {
    harness.hover_at(pos);
    harness.step();
    for pressed in [true, false] {
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        harness.step();
    }
}

/// Replaces the text of the field named `label`, which `type_text` alone would append to.
pub fn replace_text(harness: &mut Harness<'static, App>, label: &str, text: &str) {
    let field = harness.get_by_label(label);
    field.focus();
    harness.key_combination_modifiers(Modifiers::COMMAND, &[Key::A]);
    harness.get_by_label(label).type_text(text);
    run_settled(harness);
}

/// Drives the app the way eframe does, for as many frames as the test needs.
pub fn harness(env: Env) -> Harness<'static, App> {
    // Tall enough that the longest page, Settings, needs no scrolling: clicks land on the center
    // of a widget, which must be on screen.
    harness_sized(env, Vec2::new(1000.0, 1600.0))
}

/// Like `harness`, in a window of `size`.
pub fn harness_sized(env: Env, size: Vec2) -> Harness<'static, App> {
    Harness::builder().with_size(size).build_ui_state(
        |ui, app| {
            let mut frame = eframe::Frame::_new_kittest();
            eframe::App::ui(app, ui, &mut frame);
        },
        App::new(env),
    )
}

/// Whether any node's label contains `text`, which is how these tests ask "is this on screen".
pub fn shows(harness: &Harness<'static, App>, text: &str) -> bool {
    harness.query_all_by_label_contains(text).next().is_some()
}

/// Like `shows`, but `\` counts as `/`: on Windows a path joined from `/`-separated parts
/// shows both separators.
pub fn shows_path(harness: &Harness<'static, App>, text: &str) -> bool {
    let want = text.replace('\\', "/");
    let shown = |node: &AccessKitNode<'_>| {
        let label = match node.role() {
            Role::Label => node.value(),
            _ => node.label(),
        };
        label.is_some_and(|label| label.replace('\\', "/").contains(&want))
    };
    harness.query_all(by().predicate(shown)).next().is_some()
}

/// Runs frames until `ready` holds, or fails saying what never happened.
///
/// `step`, not `run`: a screen with a job in flight keeps asking to be redrawn, which is what
/// `run` waits to stop.
pub fn run_until(
    harness: &mut Harness<'static, App>,
    what: &str,
    ready: impl Fn(&Harness<'static, App>) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        harness.step();
        if ready(harness) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; the screen shows:\n{}",
            screen(harness)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The text of every node on screen, one line each with its role and a disabled one marked, so
/// a timeout says what the app showed instead.
pub fn screen(harness: &Harness<'static, App>) -> String {
    let lines: Vec<String> = (harness.query_all(by()))
        .filter_map(|node| {
            let node = node.accesskit_node();
            let text = match node.role() {
                Role::Label => node.value(),
                _ => node.label(),
            }
            .filter(|text| !text.is_empty())?;
            let disabled = if node.is_disabled() {
                " (disabled)"
            } else {
                ""
            };
            Some(format!("{:?}: {text}{disabled}", node.role()))
        })
        .collect();
    lines.join("\n")
}

/// Runs frames until the results show `result` and the backup job has ended, the cleanup after
/// the games included.
pub fn run_until_backed_up(harness: &mut Harness<'static, App>, result: &str) {
    run_until(harness, "the backup to finish", |h| {
        shows(h, result) && !shows(h, "Cancel backup")
    });
}

/// Presses Back up on the Backup tab before any scan, so only this PC's unsent custom games and
/// rules are saved (ADR-0029), and waits until it ends showing `result`.
pub fn back_up_unsent(harness: &mut Harness<'static, App>, result: &str) {
    harness.state_mut().set_tab(Tab::Backup);
    // The button waits for what to back up to load.
    run_until(harness, "Back up to be enabled", |h| {
        h.query_by_label("Back up")
            .is_some_and(|button| !button.accesskit_node().is_disabled())
    });
    harness.get_by_label("Back up").click();
    run_until(harness, "the backup", |h| {
        shows(h, result)
            && !shows(h, "Checking the repository")
            && !shows(h, "Saving the custom games")
    });
    run_settled(harness);
}

/// Runs frames until the screen stops asking to be redrawn.
///
/// Unlike `run`, a job in flight (a config save, say) is waited out instead of panicking when
/// it outlasts the step budget.
pub fn run_settled(harness: &mut Harness<'static, App>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while harness.run_ok().is_none() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting to settle; the screen shows:\n{}",
            screen(harness)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Runs frames until the startup jobs are done: the repository is open and the manifest loaded.
pub fn run_until_ready(harness: &mut Harness<'static, App>) {
    run_until(harness, "the repository to open", |h| {
        !shows(h, "Opening the repository") && !shows(h, "Manifest: loading")
    });
}
