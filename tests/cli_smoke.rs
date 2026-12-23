//! Headless smoke tests: drive the real `scl` binary over a pipe (no pty needed)
//! and check the command surface renders. The raw-mode interactive UI needs a
//! real terminal, so it isn't covered here.

use std::io::Write;
use std::process::{Command, Output, Stdio};

/// `scl`'s stdout. A run that fails panics with its exit status and stderr, so
/// a test on a platform nobody has at hand says what actually went wrong.
fn stdout_of(output: Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "scl exited with {}\n--- stderr ---\n{}\n--- stdout ---\n{stdout}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    stdout
}

fn run(input: &str) -> String {
    let bin = env!("CARGO_BIN_EXE_scl");
    let mut child = Command::new(bin)
        .arg("--no-color")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn scl");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write commands");
    stdout_of(child.wait_with_output().expect("wait scl"))
}

/// Run `scl` with an isolated `XDG_CONFIG_HOME` holding the given
/// `config.toml`, so the config-to-panel path is tested end to end.
fn run_with_config(input: &str, config_toml: &str) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "scl-smoke-cfg-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(dir.join("soundclied")).expect("config dir");
    std::fs::write(dir.join("soundclied/config.toml"), config_toml).expect("config.toml");
    let bin = env!("CARGO_BIN_EXE_scl");
    let mut child = Command::new(bin)
        .arg("--no-color")
        .env("XDG_CONFIG_HOME", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn scl");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write commands");
    let output = child.wait_with_output().expect("wait scl");
    let _ = std::fs::remove_dir_all(&dir);
    stdout_of(output)
}

#[test]
fn help_lists_the_command_surface() {
    let out = run("help\nquit\n");
    for needle in [
        "settings",
        "themes",
        "find",
        "playlists",
        "queue",
        "history",
        "player",
    ] {
        assert!(out.contains(needle), "help is missing {needle:?}");
    }
}

#[test]
fn settings_prints_toggle_states_over_a_pipe() {
    let out = run("settings\nquit\n");
    assert!(
        out.contains("[on ]") || out.contains("[off]"),
        "settings should print its toggles: {out}"
    );
    assert!(out.contains("Bottom player bar"));
}

#[test]
fn help_reports_the_play_radio() {
    let out = run("help\nquit\n");
    assert!(
        out.contains("similar-tracks radio"),
        "play help should mention the radio"
    );
}

#[test]
fn settings_reflect_the_config_file_end_to_end() {
    let out = run_with_config(
        "settings\nquit\n",
        "[player]\nvolume = 33.0\n[settings]\ncover_art = false\nradio = false\nhome_on_launch = false\nhistory_cap = 100\nsearch_limit = 40\n",
    );
    assert!(
        out.contains("[off] Cover art in views"),
        "cover_art=false should show off: {out}"
    );
    assert!(
        out.contains("[off] Auto radio extend"),
        "radio=false should show off: {out}"
    );
    assert!(
        out.contains("[off] Home mix on launch"),
        "home_on_launch=false should show off: {out}"
    );
    assert!(
        out.contains("[100] History length"),
        "history_cap=100 should show: {out}"
    );
    assert!(
        out.contains("[ 33] Startup volume"),
        "volume=33 should show: {out}"
    );
    assert!(
        out.contains("[ 40] Search results"),
        "search_limit=40 should show: {out}"
    );
    assert!(
        out.contains("[on ] Bottom player bar"),
        "unset toggles stay on: {out}"
    );
}

#[test]
fn settings_defaults_survive_an_empty_config() {
    // No file at all: every toggle on, shipped defaults for the values.
    let out = run_with_config("settings\nquit\n", "");
    for row in [
        "[on ] Bottom player bar",
        "[on ] Live suggestions",
        "[on ] Shimmer animation",
        "[on ] Cover art in views",
        "[on ] Auto radio extend",
        "[on ] Home mix on launch",
    ] {
        assert!(out.contains(row), "default should be on: {row} in {out}");
    }
    assert!(out.contains("[ 50] History length"), "default cap: {out}");
    assert!(
        out.contains("[ 25] Search results"),
        "default search: {out}"
    );
    assert!(
        out.contains("Color theme: soundcloud"),
        "piped settings shows the theme row: {out}"
    );
    assert!(
        out.contains("interactive:"),
        "piped settings hints at the interactive keys: {out}"
    );
    assert!(
        out.contains("[ 50] Startup volume"),
        "default volume: {out}"
    );
}
