//! Which browser opens web links on this computer.
//!
//! macOS keeps it in the Launch Services preferences, Linux desktops answer
//! through `xdg-settings`, and Windows has a shell function for it.

/// How a browser stores its cookies, which decides how `scl` gets a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Firefox,
    Safari,
    Chromium,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultBrowser {
    pub name: &'static str,
    pub family: Family,
    /// The program and the arguments that must come first. Empty on macOS,
    /// where `open` starts browsers.
    pub command: Vec<String>,
}

/// What a browser's bundle id, desktop file or program is called, most
/// specific first ("chromium" also contains "chrom").
const KNOWN: &[(&str, &str, Family)] = &[
    ("firefox", "Firefox", Family::Firefox),
    ("safari", "Safari", Family::Safari),
    ("helium", "Helium", Family::Chromium),
    ("brave", "Brave", Family::Chromium),
    ("edge", "Edge", Family::Chromium),
    ("vivaldi", "Vivaldi", Family::Chromium),
    ("opera", "Opera", Family::Chromium),
    ("thebrowser", "Arc", Family::Chromium),
    ("chromium", "Chromium", Family::Chromium),
    ("chrome", "Chrome", Family::Chromium),
];

/// The default browser, if it can be found and is one `scl` knows.
pub fn detect() -> Option<DefaultBrowser> {
    platform::detect()
}

fn known(id: &str, command: Vec<String>) -> Option<DefaultBrowser> {
    let id = id.to_lowercase();
    KNOWN
        .iter()
        .find(|(word, ..)| id.contains(word))
        .map(|&(_, name, family)| DefaultBrowser {
            name,
            family,
            command,
        })
}

#[cfg(unix)]
fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(Into::into)
}

/// The bundle id that handles `https` in Launch Services' `LSHandlers` list.
/// Safari has no entry until another browser has been the default.
#[cfg(any(target_os = "macos", test))]
fn https_handler(handlers: &serde_json::Value) -> Option<String> {
    let handler = handlers.as_array()?.iter().find(|handler| {
        handler["LSHandlerURLScheme"]
            .as_str()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
    });
    Some(match handler {
        Some(handler) => handler["LSHandlerRoleAll"].as_str()?.to_string(),
        None => "com.apple.Safari".into(),
    })
}

/// The program of a desktop file's `Exec=` line and its fixed arguments:
/// without the `env NAME=value` in front, and without the `%U` and `@@u`
/// placeholders for the link.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn exec_command(desktop_file: &str) -> Vec<String> {
    let Some(exec) = desktop_file
        .lines()
        .find_map(|line| line.trim().strip_prefix("Exec="))
    else {
        return Vec::new();
    };
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for ch in exec.chars() {
        match ch {
            '"' => quoted = !quoted,
            ' ' if !quoted => words.push(std::mem::take(&mut word)),
            _ => word.push(ch),
        }
    }
    words.push(word);
    words
        .into_iter()
        .filter(|word| !word.is_empty())
        .skip_while(|word| word == "env" || (word.contains('=') && !word.starts_with(['-', '/'])))
        .filter(|word| !word.starts_with('%') && !word.starts_with("@@"))
        .collect()
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{DefaultBrowser, home, https_handler, known};

    pub(super) fn detect() -> Option<DefaultBrowser> {
        let preferences = home()?.join(
            "Library/Preferences/com.apple.LaunchServices/com.apple.launchservices.secure.plist",
        );
        let output = std::process::Command::new("plutil")
            .args(["-extract", "LSHandlers", "json", "-o", "-"])
            .arg(preferences)
            .output()
            .ok()?;
        let handlers = serde_json::from_slice(&output.stdout).ok()?;
        known(&https_handler(&handlers)?, Vec::new())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use super::{DefaultBrowser, exec_command, home, known};

    pub(super) fn detect() -> Option<DefaultBrowser> {
        let id = ask("xdg-settings", &["get", "default-web-browser"])
            .or_else(|| ask("xdg-mime", &["query", "default", "x-scheme-handler/https"]))?;
        let file = data_dirs()
            .into_iter()
            .map(|dir| dir.join("applications").join(&id))
            .find_map(|path| std::fs::read_to_string(path).ok());
        known(&id, file.map(|f| exec_command(&f)).unwrap_or_default())
    }

    fn ask(program: &str, args: &[&str]) -> Option<String> {
        let output = Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let answer = String::from_utf8(output.stdout).ok()?.trim().to_string();
        (output.status.success() && !answer.is_empty()).then_some(answer)
    }

    /// Where desktop files live, the user's own first.
    fn data_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => dirs.push(PathBuf::from(dir)),
            None => dirs.extend(home().map(|home| home.join(".local/share"))),
        }
        let shared = std::env::var_os("XDG_DATA_DIRS")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        dirs.extend(std::env::split_paths(&shared));
        dirs.extend(home().map(|home| home.join(".local/share/flatpak/exports/share")));
        dirs.push("/var/lib/flatpak/exports/share".into());
        dirs.push("/var/lib/snapd/desktop".into());
        dirs
    }
}

#[cfg(windows)]
mod platform {
    use std::path::Path;

    use windows::Win32::UI::Shell::{ASSOCF_NONE, ASSOCSTR_EXECUTABLE, AssocQueryStringW};
    use windows::core::{PWSTR, w};

    use super::{DefaultBrowser, known};

    pub(super) fn detect() -> Option<DefaultBrowser> {
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        // SAFETY: `buffer` outlives the call and `length` is its size.
        unsafe {
            AssocQueryStringW(
                ASSOCF_NONE,
                ASSOCSTR_EXECUTABLE,
                w!("https"),
                w!("open"),
                Some(PWSTR(buffer.as_mut_ptr())),
                &mut length,
            )
        }
        .ok()
        .ok()?;
        // The length counts the closing NUL.
        let program = String::from_utf16_lossy(&buffer[..(length as usize).saturating_sub(1)]);
        let file = Path::new(&program).file_stem()?.to_string_lossy();
        known(&file, vec![program.clone()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsers_are_known_by_every_systems_name_for_them() {
        for (id, name, family) in [
            ("net.imput.helium", "Helium", Family::Chromium),
            ("com.google.Chrome", "Chrome", Family::Chromium),
            ("company.thebrowser.Browser", "Arc", Family::Chromium),
            ("com.apple.Safari", "Safari", Family::Safari),
            ("google-chrome.desktop", "Chrome", Family::Chromium),
            ("chromium_chromium.desktop", "Chromium", Family::Chromium),
            ("org.mozilla.firefox.desktop", "Firefox", Family::Firefox),
            ("msedge", "Edge", Family::Chromium),
            ("brave", "Brave", Family::Chromium),
        ] {
            let browser = known(id, Vec::new()).unwrap_or_else(|| panic!("{id} is unknown"));
            assert_eq!((browser.name, browser.family), (name, family), "{id}");
        }
        assert_eq!(known("org.gnome.Epiphany.desktop", Vec::new()), None);
    }

    #[test]
    fn launch_services_names_the_https_handler() {
        let handlers = serde_json::json!([
            {"LSHandlerURLScheme": "mailto", "LSHandlerRoleAll": "com.apple.mail"},
            {"LSHandlerURLScheme": "https", "LSHandlerRoleAll": "com.brave.browser"},
        ]);
        assert_eq!(
            https_handler(&handlers).as_deref(),
            Some("com.brave.browser")
        );
        assert_eq!(
            https_handler(&serde_json::json!([])).as_deref(),
            Some("com.apple.Safari")
        );
    }

    #[test]
    fn desktop_files_give_the_command() {
        let command = |exec: &str| exec_command(&format!("[Desktop Entry]\nName=x\nExec={exec}\n"));
        assert_eq!(
            command("/usr/bin/google-chrome-stable %U"),
            ["/usr/bin/google-chrome-stable"]
        );
        assert_eq!(
            command("env BAMF_DESKTOP_FILE_HINT=/var/lib/x.desktop /snap/bin/chromium %U"),
            ["/snap/bin/chromium"]
        );
        assert_eq!(
            command(
                "/usr/bin/flatpak run --branch=stable --command=/app/bin/chrome --file-forwarding com.google.Chrome @@u %U @@"
            ),
            [
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "--command=/app/bin/chrome",
                "--file-forwarding",
                "com.google.Chrome"
            ]
        );
        assert_eq!(
            command("\"/opt/my browser/brave\" --incognito %u"),
            ["/opt/my browser/brave", "--incognito"]
        );
        assert!(exec_command("[Desktop Entry]\nName=x\n").is_empty());
    }
}
