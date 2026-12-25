//! The hotkey file Mochi ships with.

/// The hotkey file `mochic quickstart` writes when there is none.
///
/// It holds the everyday commands on one screen; the rest, stacking among them,
/// are listed by `mochic --help`. The layout is the one
/// most tiling users already have in their fingers, h j k l for focus and the
/// same keys with Shift to move.
///
/// The tests below hold it to the grammar, so a command that is renamed or
/// dropped cannot leave a broken file behind for the next person who runs
/// `quickstart`.
pub const DEFAULT: &str = r"# Mochi hotkeys. Saved changes are picked up at once, no restart.
#
# Syntax:   modifier + modifier + key : command
# Commands: anything `mochic` takes, without the `mochic`. See `mochic --help`.
#           A line that does not start with a Mochi command is run by the shell.
# Modes:    keys inside a `mode <name> { ... }` block work only in that mode.
#
# The way out is alt + shift + e. It stops Mochi, puts every window it was
# hiding back on screen, takes the borders down and unbinds these keys. The
# windows keep the size and place of their last tile. It is the last line of
# this file.
.shell powershell

# Nothing here sits on alt with a bare letter except the focus keys. Alt with
# a letter is how Windows opens a menu -- alt+f is File, alt+d is the address
# bar in every browser -- and a window manager that takes those away does it
# everywhere, from the moment it starts, with nothing on screen to say why.
# Where a key could say what it does, it does: alt with plus and minus for
# bigger and smaller, alt with comma and period for previous and next.

# Focus
alt + h                 : focus left
alt + j                 : focus down
alt + k                 : focus up
alt + l                 : focus right

# The arrow keys are deliberately not bound here. Alt with an arrow is already
# taken across Windows: alt + left and alt + right are Back and Forward in
# every browser, and alt + up is the parent folder in Explorer. A window
# manager that binds them takes those away the moment it starts, everywhere,
# with nothing on screen to say why. Add them if you would rather have them:
#   alt + left : focus left
#   alt + down : focus down
#   alt + up   : focus up
#   alt + right: focus right

# Move the focused window. At a screen edge it crosses to the next monitor.
alt + shift + h         : move left
alt + shift + j         : move down
alt + shift + k         : move up
alt + shift + l         : move right
alt + shift + left      : move left
alt + shift + down      : move down
alt + shift + up        : move up
alt + shift + right     : move right

# Resize: u and p for width, i and o for height
alt + shift + u         : resize-axis horizontal decrease
alt + shift + p         : resize-axis horizontal increase
alt + shift + i         : resize-axis vertical decrease
alt + shift + o         : resize-axis vertical increase

# Or resize with the focus keys. alt + shift + s enters resize mode, where h
# and l make the window narrower and wider and j and k make it taller and
# shorter, as often as you like. Esc or Enter leaves. In the mode the only
# other Mochi keys are the way out, Pause, alt + f12 and alt + shift + e, and
# every other key reaches the application, so typing still types. Pause and
# alt + f12 leave the mode as well. Not alt + r: alt with a bare letter
# belongs to Windows (see the top of this file), and alt + shift + r reloads
# this file.
alt + shift + s         : mode resize

mode resize {
    h                   : resize-axis horizontal decrease
    j                   : resize-axis vertical increase
    k                   : resize-axis vertical decrease
    l                   : resize-axis horizontal increase
    esc                 : mode default
    enter               : mode default
    pause               : toggle-pause
    alt + f12           : toggle-pause
    alt + shift + e     : stop
}

# Window state
alt + shift + space     : toggle-float
alt + plus              : toggle-maximize
alt + shift + f         : toggle-monocle
alt + minus             : minimize
alt + shift + q         : close

# Layout
alt + shift + v         : cycle-layout next
alt + shift + x         : flip-layout horizontal
alt + shift + y         : flip-layout vertical
alt + shift + return    : promote

# Workspaces
alt + comma             : cycle-workspace previous
alt + period            : cycle-workspace next
alt + grave             : focus-last-workspace
alt + [1,2,3,4,5,6,7,8,9]         : focus-workspace [0,1,2,3,4,5,6,7,8]
alt + shift + [1,2,3,4,5,6,7,8,9] : move-to-workspace [0,1,2,3,4,5,6,7,8]

# Mochi itself.
#
# The Pause key turns tiling off and on. One key, because it is the one you
# reach for when the window manager is in your way, and nothing else on Windows
# uses it on its own. alt + f12 does the same on a keyboard that has no Pause
# key. Off means Mochi stops touching windows and leaves them where they are;
# on puts them back in their tiles. The daemon keeps running either way, which
# is why the key still works while it is off.
#
# Game mode pauses tiling and gives the game every key but this
# one; press it again to come back.
alt + shift + g         : toggle-game-mode
pause                   : toggle-pause
alt + f12               : toggle-pause
alt + shift + r         : reload-configuration
alt + shift + w         : retile
alt + shift + e         : stop
";

/// The keys that turn tiling off and stop Mochi, the same lines as in
/// [`DEFAULT`]. They are bound when the hotkey file is missing or cannot be
/// read, so the way out never depends on that file.
pub const WAY_OUT: &str = "\
pause                   : toggle-pause
alt + f12               : toggle-pause
alt + shift + e         : stop
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Bindings, Trigger};

    #[test]
    fn the_shipped_file_parses_with_nothing_left_over() {
        let (bindings, errors) = Bindings::parse_lossy(DEFAULT);
        assert!(
            errors.is_empty(),
            "the shipped hotkeys do not parse: {errors:?}"
        );
        assert!(bindings.len() >= 50, "only {} bindings", bindings.len());
    }

    #[test]
    fn every_line_of_the_shipped_file_is_a_mochi_command() {
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        let everything = bindings
            .iter()
            .chain(bindings.modes().flat_map(crate::Mode::iter));
        for binding in everything {
            assert!(
                matches!(binding.action, Action::Command(_) | Action::Mode(_)),
                "line {} is not a Mochi command: {}",
                binding.line,
                binding.source
            );
        }
    }

    #[test]
    fn the_shipped_resize_mode_does_what_the_file_says() {
        use crate::ModeState;
        use mochi_client::{Axis, Command, Sizing};

        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        let key = |text: &str| text.parse::<Trigger>().expect("spelled right");
        let resize = |axis, sizing| Action::Command(Command::ResizeAxis { axis, sizing });

        let modes: Vec<&str> = bindings.modes().map(crate::Mode::name).collect();
        assert_eq!(modes, ["resize"]);

        for leave in ["esc", "enter"] {
            let mut state = ModeState::new();
            let enter = state
                .press(&bindings, key("alt + shift + s"), |_| true)
                .expect("alt + shift + s enters the mode");
            assert_eq!(enter.action, Action::Mode("resize".to_owned()));
            assert_eq!(bindings.mode_name(state.active()), "resize");

            for (text, action) in [
                ("h", resize(Axis::Horizontal, Sizing::Decrease)),
                ("j", resize(Axis::Vertical, Sizing::Increase)),
                ("k", resize(Axis::Vertical, Sizing::Decrease)),
                ("l", resize(Axis::Horizontal, Sizing::Increase)),
            ] {
                let fired = state.press(&bindings, key(text), |_| true);
                assert_eq!(fired.map(|b| &b.action), Some(&action), "{text}");
            }
            // Typing still types, and the top-level keys are asleep.
            for text in ["a", "e", "space", "alt + h", "alt + shift + r"] {
                assert!(
                    state.press(&bindings, key(text), |_| true).is_none(),
                    "{text} was taken in resize mode"
                );
            }
            state.press(&bindings, key(leave), |_| true);
            assert!(state.active().is_default(), "{leave} did not leave");
            assert!(state.press(&bindings, key("h"), |_| true).is_none());
        }
    }

    #[test]
    fn the_resize_mode_key_is_free_of_the_rest_of_the_file() {
        // The chord is not alt + r on purpose: alt with a bare letter belongs
        // to Windows menus, which the test below holds the file to, and
        // alt + shift + r is already the reload.
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        let bound = |text: &str| {
            bindings
                .get(text.parse::<Trigger>().expect("spelled right"))
                .map(|binding| binding.source.clone())
        };
        assert_eq!(bound("alt + shift + s").as_deref(), Some("mode resize"));
        assert_eq!(bound("alt + r"), None);
        assert_eq!(
            bound("alt + shift + r").as_deref(),
            Some("reload-configuration")
        );
    }

    #[test]
    fn the_shipped_file_leaves_the_windows_wide_alt_arrow_shortcuts_alone() {
        // alt + left and alt + right are Back and Forward in every browser on
        // Windows, and alt + up is the parent folder in Explorer. Binding them
        // takes those away from the user everywhere, silently, from the moment
        // Mochi starts. Whoever adds them back has to delete this test first
        // and read why.
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        for key in ["alt + left", "alt + right", "alt + up", "alt + down"] {
            assert!(
                bindings
                    .get(
                        key.parse::<Trigger>()
                            .expect("the test spells its triggers right")
                    )
                    .is_none(),
                "{key} is bound, and it belongs to Windows"
            );
        }
    }

    #[test]
    fn the_arrow_lines_the_file_offers_work_when_the_hash_is_deleted() {
        // The file tells the reader they can have the arrow keys back by
        // uncommenting four lines. That instruction has to be true, including
        // the indentation those lines are written with.
        let restored: String = DEFAULT
            .lines()
            .map(|line| line.strip_prefix('#').unwrap_or(line))
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        let bindings = Bindings::parse_lossy(&restored).0;
        for (key, command) in [
            ("alt + left", "focus left"),
            ("alt + down", "focus down"),
            ("alt + up", "focus up"),
            ("alt + right", "focus right"),
        ] {
            assert_eq!(
                bindings
                    .get(key.parse::<Trigger>().expect("spelled right"))
                    .map(|binding| binding.source.clone())
                    .as_deref(),
                Some(command),
                "uncommenting did not give back {key}"
            );
        }
    }

    #[test]
    fn turning_tiling_off_and_on_never_needs_more_than_two_keys() {
        // The binding someone reaches for when the window manager is in the
        // way. It has to be reachable without looking and without a chord: a
        // three-key combination to undo something that is actively annoying
        // you is a design that has not been used in anger.
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        let bound = |text: &str| {
            bindings
                .get(text.parse::<Trigger>().expect("spelled right"))
                .map(|binding| binding.source.clone())
        };
        assert_eq!(bound("pause").as_deref(), Some("toggle-pause"));
        assert_eq!(bound("alt + f12").as_deref(), Some("toggle-pause"));
    }

    #[test]
    fn nothing_but_the_focus_keys_sits_on_a_bare_alt_letter() {
        // Alt with a letter is how Windows opens a menu: alt+f is File, alt+d
        // is the address bar in every browser. Binding those takes them away
        // in every application, from the moment Mochi starts, with nothing on
        // screen to say why -- it presents as the application being broken.
        // Only h/j/k/l are worth the cost, because they are the one set a
        // tiling user reaches for constantly and the convention everywhere.
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        for letter in 'a'..='z' {
            let trigger = format!("alt + {letter}");
            let Ok(parsed) = trigger.parse::<Trigger>() else {
                continue;
            };
            if bindings.get(parsed).is_some() {
                assert!(
                    matches!(letter, 'h' | 'j' | 'k' | 'l'),
                    "alt + {letter} is bound, and Windows wants it"
                );
            }
        }
    }

    #[test]
    fn the_shipped_file_always_has_a_way_out() {
        // A window manager that rearranges every window the moment it starts
        // has to be stoppable from the keyboard by someone who has not read
        // the manual. This is the one binding that must never go missing.
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        assert_eq!(
            bindings
                .get("alt + shift + e".parse::<Trigger>().expect("spelled right"))
                .map(|binding| binding.source.clone())
                .as_deref(),
            Some("stop"),
        );
        assert!(
            DEFAULT.contains("The way out is alt + shift + e"),
            "the file no longer says how to get out of it"
        );
    }

    #[test]
    fn the_way_out_on_its_own_is_the_way_out_of_the_shipped_file() {
        let way_out = Bindings::parse(WAY_OUT).expect("the way out parses");
        let shipped = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        assert_eq!(way_out.len(), 3);
        for key in ["pause", "alt + f12", "alt + shift + e"] {
            let trigger = key.parse::<Trigger>().expect("spelled right");
            let source = |bindings: &Bindings| bindings.get(trigger).map(|b| b.source.clone());
            assert!(source(&way_out).is_some(), "{key} is not in the way out");
            assert_eq!(source(&way_out), source(&shipped), "{key}");
        }
    }

    /// The paragraph of `doc` that starts with `start`, on one line.
    fn paragraph(doc: &str, start: &str) -> String {
        let from = doc.find(start).expect("the paragraph is there");
        let rest = &doc[from..];
        let text = &rest[..rest.find("\n\n").unwrap_or(rest.len())];
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    const README: &str = include_str!("../../../README.md");

    #[test]
    fn the_way_out_in_the_readme_says_it_does_not_reach_an_administrator_window() {
        let way_out = paragraph(README, "Know the way out");
        assert!(way_out.contains("administrator"), "{way_out}");
    }

    const HOTKEYS: &str = include_str!("../../../docs/hotkeys.md");

    #[test]
    fn pause_is_said_to_keep_the_other_workspaces_hidden() {
        for text in [
            paragraph(HOTKEYS, "`Pause` turns tiling off and on."),
            paragraph(README, "Know the way out"),
        ] {
            assert!(text.contains("other workspaces stay hidden"), "{text}");
        }
    }

    #[test]
    fn stopping_is_not_said_to_put_windows_back_where_they_were() {
        assert!(!DEFAULT.contains("the way it found it"));
        assert!(!HOTKEYS.contains("Nothing about the desktop is left changed"));
        for text in [
            paragraph(DEFAULT, "# The way out is alt + shift + e."),
            paragraph(HOTKEYS, "`alt + shift + e` is the way out for good."),
        ] {
            assert!(text.contains("last tile"), "{text}");
        }
    }

    #[test]
    fn the_shipped_file_runs_its_shell_lines_with_a_shell_every_windows_has() {
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        assert!(
            matches!(
                bindings.shell(),
                crate::Shell::Cmd | crate::Shell::Powershell
            ),
            "{:?}",
            bindings.shell()
        );
    }

    #[test]
    fn the_way_out_works_inside_the_shipped_resize_mode() {
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        let resize = bindings.mode_id("resize").expect("the mode is there");
        for (key, command) in [
            ("alt + shift + e", "stop"),
            ("pause", "toggle-pause"),
            ("alt + f12", "toggle-pause"),
        ] {
            let trigger = key.parse::<Trigger>().expect("spelled right");
            assert_eq!(
                bindings
                    .get_in(resize, trigger)
                    .map(|binding| binding.source.as_str()),
                Some(command),
                "{key}"
            );
        }
    }

    #[test]
    fn pause_in_the_shipped_resize_mode_gives_every_key_back() {
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        let key = |text: &str| text.parse::<Trigger>().expect("spelled right");
        for pause in ["pause", "alt + f12"] {
            let mut state = crate::ModeState::new();
            state.press(&bindings, key("alt + shift + s"), |_| true);
            assert_eq!(bindings.mode_name(state.active()), "resize");
            let fired = state.press(&bindings, key(pause), |_| true);
            assert_eq!(fired.map(|b| b.source.as_str()), Some("toggle-pause"));
            for text in ["h", "j", "k", "l", "esc", "enter"] {
                assert!(
                    state.press(&bindings, key(text), |_| true).is_none(),
                    "{text} is still taken after {pause}"
                );
            }
            let fired = state.press(&bindings, key(pause), |_| true);
            assert_eq!(fired.map(|b| b.source.as_str()), Some("toggle-pause"));
            assert!(state.active().is_default());
        }
    }

    #[test]
    fn an_empty_file_binds_no_key_at_all() {
        for text in ["", "\n", "# no keys here\n"] {
            let bindings = Bindings::parse(text).expect("an empty file parses");
            assert!(bindings.is_empty(), "{text:?}");
        }
        let text = paragraph(HOTKEYS, "Without the file, only");
        assert!(text.contains("empty"), "{text}");
        assert!(text.contains("--no-hotkeys"), "{text}");
    }

    #[test]
    fn the_documentation_does_not_say_the_shipped_file_binds_every_command() {
        // Stacking, for one, has no key in it.
        assert!(!DEFAULT.contains("cycle-stack"));
        let text = paragraph(HOTKEYS, "`mochic quickstart` writes a hotkey file");
        assert!(!text.contains("every command worth a key"), "{text}");
    }

    #[test]
    fn the_shipped_file_binds_the_keys_the_documentation_promises() {
        let bindings = Bindings::parse(DEFAULT).expect("the shipped hotkeys parse");
        let bound = |text: &str| {
            bindings
                .get(
                    text.parse::<Trigger>()
                        .expect("the test spells its triggers right"),
                )
                .map(|binding| binding.source.clone())
        };
        assert_eq!(
            bound("alt + shift + g").as_deref(),
            Some("toggle-game-mode")
        );
        assert_eq!(bound("alt + h").as_deref(), Some("focus left"));
        assert_eq!(bound("alt + shift + h").as_deref(), Some("move left"));
        assert_eq!(bound("alt + 3").as_deref(), Some("focus-workspace 2"));
        assert_eq!(
            bound("alt + shift + 9").as_deref(),
            Some("move-to-workspace 8")
        );
    }
}
