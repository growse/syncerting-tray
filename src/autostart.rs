//! Autostart for the tray itself, via an XDG autostart desktop entry.
//!
//! This is deliberately not the mechanism used for Syncthing: the daemon is a
//! background service and belongs to systemd, whereas the tray is a desktop
//! application that should start with the desktop session and stop with it.
//! `~/.config/autostart` is what the desktop reads for that.
//!
//! The entry is generated rather than copied from `resources/`, because
//! `cargo install` puts only the binary on the system and the source tree will
//! not be there at runtime.

use anyhow::{Context, Result, anyhow};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "syncerting-tray.desktop";

/// Location of the autostart entry.
pub fn desktop_file_path() -> Result<PathBuf> {
    let dir = dirs::config_dir()
        .ok_or_else(|| anyhow!("cannot determine the user config directory"))?
        .join("autostart");
    Ok(dir.join(FILE_NAME))
}

/// Directories a bare command name in `Exec` can be relied on to resolve from.
///
/// systemd turns autostart entries into units very early in login, before the
/// session has added directories such as `~/.local/bin` or `~/.cargo/bin` to
/// `PATH`, and silently skips any entry whose command it cannot find.
const LOGIN_PATH: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];

/// Whether the tray will start with the desktop session.
///
/// An entry that exists but cannot launch anything reads as off, so that
/// ticking the menu item replaces it with a working one.
pub fn is_enabled() -> bool {
    desktop_file_path()
        .and_then(|path| Ok(std::fs::read_to_string(path)?))
        .is_ok_and(|text| entry_is_live(&text))
}

/// Whether a desktop entry is switched on and names a command that will be
/// found at login.
///
/// A `Hidden=true` entry counts as disabled: that is how the spec, and several
/// desktop settings panels, switch an entry off without deleting it.
fn entry_is_live(text: &str) -> bool {
    let hidden = text
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("hidden=true"));
    let program = text
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "Exec")
        .and_then(|(_, exec)| exec_program(exec));

    !hidden && program.is_some_and(|program| resolves_at_login(&program))
}

/// The program an `Exec` value runs, looking through the `env NAME=value`
/// prefix that [`desktop_entry`] adds for a custom icon style.
fn exec_program(exec: &str) -> Option<String> {
    let mut args = split_exec(exec).into_iter();
    let first = args.next()?;
    if first == "env" || first == "/usr/bin/env" {
        args.find(|arg| !arg.contains('='))
    } else {
        Some(first)
    }
}

/// Split an `Exec` value into arguments, undoing [`quote_exec`].
fn split_exec(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current: Option<String> = None;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                current.get_or_insert_default();
            }
            '\\' if quoted => current.get_or_insert_default().extend(chars.next()),
            c if c.is_whitespace() && !quoted => args.extend(current.take()),
            c => current.get_or_insert_default().push(c),
        }
    }
    args.extend(current);
    args
}

fn resolves_at_login(program: &str) -> bool {
    if program.contains('/') {
        let path = Path::new(program);
        path.is_absolute() && is_executable(path)
    } else {
        LOGIN_PATH
            .iter()
            .any(|dir| is_executable(&Path::new(dir).join(program)))
    }
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Undo the ` (deleted)` marker Linux appends to the running binary's path once
/// the file has been replaced, as happens when reinstalling over a live tray.
fn strip_deleted_marker(exe: PathBuf) -> PathBuf {
    if exe.exists() {
        return exe;
    }
    exe.to_str()
        .and_then(|text| text.strip_suffix(" (deleted)"))
        .map(PathBuf::from)
        .unwrap_or(exe)
}

/// Quote a path for a desktop entry `Exec` key if it needs it.
///
/// Reserved characters would otherwise be parsed as argument separators, so a
/// binary living under a path with a space in it would silently fail to start.
fn quote_exec(path: &Path) -> String {
    let text = path.display().to_string();
    if text
        .chars()
        .any(|c| c.is_whitespace() || r#""'\`$"#.contains(c))
    {
        format!("\"{}\"", text.replace('\\', r"\\").replace('"', "\\\""))
    } else {
        text
    }
}

/// Build the desktop entry, pointing at whichever binary is running.
///
/// Using the running binary's own path means this works the same whether the
/// tray was installed to `~/.local/bin`, installed by `cargo install`, or is
/// being run straight out of `target/`.
fn desktop_entry() -> Result<String> {
    let exe = std::env::current_exe().context("locating the running executable")?;
    let exe = strip_deleted_marker(exe);
    // Resolve symlinks so the entry keeps working if the link is later moved.
    let exe = exe.canonicalize().unwrap_or(exe);
    let mut exec = quote_exec(&exe);

    // A non-default icon style is part of how the user configured this tray, so
    // carry it across; otherwise the autostarted tray would look different from
    // the one they set up.
    if let Ok(style) = std::env::var("SYNCERTING_ICON_STYLE")
        && !style.trim().is_empty()
    {
        exec = format!("env SYNCERTING_ICON_STYLE={} {exec}", style.trim());
    }

    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Syncerting Tray\n\
         GenericName=Syncthing Tray\n\
         Comment=Monitor and control Syncthing from the system tray\n\
         Exec={exec}\n\
         Icon=syncerting-tray-ok\n\
         Terminal=false\n\
         Categories=Network;FileTransfer;\n\
         Keywords=syncthing;sync;\n\
         X-GNOME-Autostart-enabled=true\n"
    ))
}

/// Turn autostart on or off.
///
/// Disabling removes the entry rather than marking it hidden, so nothing is left
/// behind pointing at a binary that may later be uninstalled.
pub fn set_enabled(enabled: bool) -> Result<()> {
    let path = desktop_file_path()?;

    if !enabled {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            // Already absent is the desired state, not a failure.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", path.display()));
            }
        }
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(&path, desktop_entry()?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entry_points_at_the_running_binary() {
        let entry = desktop_entry().expect("builds an entry");
        let exe = std::env::current_exe().unwrap();
        let exe = exe.canonicalize().unwrap_or(exe);

        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("Type=Application"));
        assert!(
            entry.contains(&exe.display().to_string()),
            "entry does not reference {}",
            exe.display()
        );
    }

    #[test]
    fn paths_needing_quotes_get_them() {
        assert_eq!(
            quote_exec(Path::new("/usr/bin/syncerting-tray")),
            "/usr/bin/syncerting-tray"
        );
        assert_eq!(
            quote_exec(Path::new("/home/a b/syncerting-tray")),
            "\"/home/a b/syncerting-tray\""
        );
    }

    #[test]
    fn the_generated_entry_reads_as_enabled() {
        assert!(entry_is_live(&desktop_entry().expect("builds an entry")));
    }

    #[test]
    fn a_hidden_entry_reads_as_disabled() {
        let live = "[Desktop Entry]\nType=Application\nExec=/bin/sh\n";
        assert!(entry_is_live(live));
        assert!(!entry_is_live(&format!("{live}Hidden=true\n")));
    }

    #[test]
    fn an_entry_that_cannot_launch_reads_as_disabled() {
        let entry = |exec: &str| format!("[Desktop Entry]\nExec={exec}\n");
        assert!(entry_is_live(&entry("sh")));
        assert!(entry_is_live(&entry(
            "env SYNCERTING_ICON_STYLE=mono /bin/sh"
        )));
        assert!(!entry_is_live(&entry("no-such-syncerting-binary")));
        assert!(!entry_is_live(&entry("/nonexistent/syncerting-tray")));
        assert!(!entry_is_live(&entry(
            "env A=b /nonexistent/syncerting-tray"
        )));
        assert!(!entry_is_live("[Desktop Entry]\nType=Application\n"));
    }

    #[test]
    fn quoted_paths_survive_a_round_trip() {
        for path in ["/a b/tray", r#"/a"b/tray"#, r"/a\b/tray", "/plain/tray"] {
            assert_eq!(
                exec_program(&quote_exec(Path::new(path))).as_deref(),
                Some(path)
            );
        }
    }

    #[test]
    fn a_replaced_binary_loses_its_deleted_marker() {
        assert_eq!(
            strip_deleted_marker("/nonexistent/tray (deleted)".into()),
            Path::new("/nonexistent/tray")
        );
        assert_eq!(strip_deleted_marker("/bin/sh".into()), Path::new("/bin/sh"));
    }
}
