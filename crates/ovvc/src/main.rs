//! The multi-call front door.
//!
//! One executable carries the window, the terminal client, the daemon, the
//! command line and the IRC gateway. It picks a component from the name it was
//! run as, so the packaged symlinks (`ovvc-gui`, `ovvc-daemon`, …) behave
//! exactly like the old separate binaries, or from the first word
//! (`ovvc daemon --online`).
//!
//! ```text
//! ovvc                     the window
//! ovvc gui                 the window
//! ovvc daemon [flags]      the daemon
//! ovvc tui [flags]         the terminal client
//! ovvc irc [flags]         the IRC gateway
//! ovvc cli <command>       the command line
//! ovvc <command>           the command line, without the word `cli`
//! ```
//!
//! The components still run as separate processes: the window and the
//! terminal client start `ovvc daemon` in the background, so the store keeps
//! its single writer and the daemon keeps owning the network and the plugins.

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

/// The five things this binary can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Component {
    Gui,
    Daemon,
    Tui,
    Irc,
    Cli,
}

impl Component {
    fn name(self) -> &'static str {
        match self {
            Self::Gui => "gui",
            Self::Daemon => "daemon",
            Self::Tui => "tui",
            Self::Irc => "irc",
            Self::Cli => "cli",
        }
    }

    /// The historical executable name for this component.
    fn bin_name(self) -> &'static str {
        match self {
            Self::Gui => "ovvc-gui",
            Self::Daemon => "ovvc-daemon",
            Self::Tui => "ovvc-tui",
            Self::Irc => "ovvc-irc",
            Self::Cli => "ovvc",
        }
    }

    fn compiled(self) -> bool {
        match self {
            Self::Gui => cfg!(feature = "gui"),
            Self::Daemon => cfg!(feature = "daemon"),
            Self::Tui => cfg!(feature = "tui"),
            Self::Irc => cfg!(feature = "irc"),
            Self::Cli => cfg!(feature = "cli"),
        }
    }
}

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let (component, from_word) = choose(&argv);
    // A leading component word is ours, not the component's.
    let mut args = argv;
    if from_word && args.len() > 1 {
        args.remove(1);
        // Clap prints the invoked name in usage and error text. Name the
        // component, so `ovvc daemon --help` reads like `ovvc-daemon --help`.
        args[0] = OsString::from(component.bin_name());
    } else if component == Component::Gui {
        // X11 derives WM_CLASS from argv[0]. A bare `ovvc` (the debug entry
        // point) must present the desktop file's window class, or the dock
        // cannot find `StartupWMClass=ovvc-gui`.
        args[0] = OsString::from(component.bin_name());
    }
    if !component.compiled() {
        eprintln!(
            "ovvc: this build has no `{}` component (rebuild with --features {})",
            component.name(),
            component.name()
        );
        return ExitCode::from(2);
    }
    match component {
        Component::Gui => report(gui(args)),
        Component::Daemon => report(daemon(args)),
        Component::Tui => report(tui(args)),
        Component::Irc => report(irc(args)),
        Component::Cli => cli(args),
    }
}

/// Pick a component from `argv[0]` first, then from the first word.
///
/// `argv[0]` is what an installed symlink or a desktop entry supplies; the word
/// is what a person types. Anything that is not one of the five names is the
/// command line, so every existing `ovvc send …` keeps working.
fn choose(argv: &[OsString]) -> (Component, bool) {
    if let Some(name) = argv.first().and_then(file_stem) {
        match name.as_str() {
            "ovvc-gui" => return (Component::Gui, false),
            "ovvc-daemon" => return (Component::Daemon, false),
            "ovvc-tui" => return (Component::Tui, false),
            "ovvc-irc" => return (Component::Irc, false),
            "ovvc-cli" => return (Component::Cli, false),
            _ => {}
        }
    }
    match argv.get(1).and_then(|arg| arg.to_str()) {
        Some("gui") => (Component::Gui, true),
        Some("daemon") => (Component::Daemon, true),
        Some("tui") => (Component::Tui, true),
        Some("irc") => (Component::Irc, true),
        Some("cli") => (Component::Cli, true),
        // No arguments at all is the common case: open the window. A build
        // without a window falls back to the command line so it still says
        // something useful.
        None if cfg!(feature = "gui") => (Component::Gui, false),
        _ => (Component::Cli, false),
    }
}

/// The executable name without its directory or `.exe`.
fn file_stem(arg: &OsString) -> Option<String> {
    Path::new(arg)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| stem.to_ascii_lowercase())
}

/// Report a component error the way `fn main() -> Result<()>` would.
fn report(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::FAILURE
        }
    }
}

/// The command line keeps its classified error prefix and exit code.
fn cli(args: Vec<OsString>) -> ExitCode {
    #[cfg(feature = "cli")]
    {
        match ovvc_cli::run_from(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                ovvc_cli::report_error(&error);
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(feature = "cli"))]
    {
        let _ = args;
        unreachable!("the caller checks that the component is compiled")
    }
}

#[cfg(feature = "gui")]
fn gui(args: Vec<OsString>) -> anyhow::Result<()> {
    ovvc_gui::desktop::run_from(args)
}

#[cfg(not(feature = "gui"))]
fn gui(_args: Vec<OsString>) -> anyhow::Result<()> {
    unreachable!("the caller checks that the component is compiled")
}

#[cfg(feature = "daemon")]
fn daemon(args: Vec<OsString>) -> anyhow::Result<()> {
    ovvc_daemon::run_from(args)
}

#[cfg(not(feature = "daemon"))]
fn daemon(_args: Vec<OsString>) -> anyhow::Result<()> {
    unreachable!("the caller checks that the component is compiled")
}

#[cfg(feature = "tui")]
fn tui(args: Vec<OsString>) -> anyhow::Result<()> {
    ovvc_tui::run_from(args)
}

#[cfg(not(feature = "tui"))]
fn tui(_args: Vec<OsString>) -> anyhow::Result<()> {
    unreachable!("the caller checks that the component is compiled")
}

#[cfg(feature = "irc")]
fn irc(args: Vec<OsString>) -> anyhow::Result<()> {
    ovvc_irc::run::run_from(args)
}

#[cfg(not(feature = "irc"))]
fn irc(_args: Vec<OsString>) -> anyhow::Result<()> {
    unreachable!("the caller checks that the component is compiled")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_symlink_name_picks_the_component_without_eating_an_argument() {
        assert_eq!(
            choose(&argv(&["/usr/bin/ovvc-daemon", "--online"])),
            (Component::Daemon, false)
        );
        assert_eq!(
            choose(&argv(&["ovvc-gui.exe", "--data-dir", "x"])),
            (Component::Gui, false)
        );
    }

    #[test]
    fn a_leading_word_picks_the_component_and_is_removed() {
        assert_eq!(choose(&argv(&["ovvc", "tui"])), (Component::Tui, true));
        assert_eq!(
            choose(&argv(&["ovvc", "daemon", "--online"])),
            (Component::Daemon, true)
        );
    }

    #[test]
    fn plain_commands_belong_to_the_cli() {
        assert_eq!(
            choose(&argv(&["ovvc", "send", "guild", "general", "hi"])),
            (Component::Cli, false)
        );
        assert_eq!(
            choose(&argv(&["ovvc", "--version"])),
            (Component::Cli, false)
        );
    }

    #[test]
    fn no_arguments_opens_the_window_when_it_is_compiled() {
        let (component, word) = choose(&argv(&["ovvc"]));
        if cfg!(feature = "gui") {
            assert_eq!((component, word), (Component::Gui, false));
        } else {
            assert_eq!((component, word), (Component::Cli, false));
        }
    }
}
