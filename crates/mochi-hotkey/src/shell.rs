//! Which shell runs the non-Mochi half of a hotkey file.
//!
//! A binding whose right-hand side is not a `mochic` command is handed to a
//! shell verbatim, the way a hotkey file expects. The file picks the shell with
//! a `.shell` line; without one the default is [`Shell::Cmd`].

/// The shells a `.shell` line can name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Shell {
    /// `cmd.exe`, the default when the file says nothing.
    #[default]
    Cmd,
    /// Windows PowerShell, the one that ships with Windows.
    Powershell,
    /// PowerShell 7 and later, installed separately.
    Pwsh,
    /// `bash`, for the Git or MSYS installs that provide one.
    Bash,
}

impl Shell {
    /// The executable to spawn, without a path so `PATH` resolves it.
    pub fn program(self) -> &'static str {
        match self {
            Self::Cmd => "cmd.exe",
            Self::Powershell => "powershell.exe",
            Self::Pwsh => "pwsh.exe",
            Self::Bash => "bash.exe",
        }
    }

    /// The tail of the command line that runs `line`, for a shell that parses
    /// its own command line rather than an argument vector.
    ///
    /// `cmd.exe` takes everything after its switch as text and applies its own
    /// quoting rules to it. Passing that text as a normal argument makes the
    /// caller quote it first, and cmd does not unquote it the way the C runtime
    /// would: `echo x > "C:\a b\c.txt"` arrives with the quotes escaped and the
    /// redirect goes nowhere. It gets the line verbatim instead. Both
    /// PowerShells split their command line the way the C runtime does, so a
    /// bare line would lose its quotes there. `None` means the shell follows
    /// the usual argument rules and [`Shell::args_for`] is right.
    ///
    /// cmd gets the line inside one more pair of quotes, after `/S`. Bare
    /// after `/C`, a line that starts with a quote loses its first and its
    /// last quote unless that one pair around a program's name is all it
    /// holds, so a quoted program path with a quoted argument falls apart.
    /// With `/S` cmd strips exactly the outer pair and runs the line as typed.
    #[must_use]
    pub fn raw_tail(self, line: &str) -> Option<String> {
        match self {
            Self::Cmd => Some(format!(r#"/S /C "{line}""#)),
            Self::Powershell | Self::Pwsh | Self::Bash => None,
        }
    }

    /// The full argument vector that makes [`Shell::program`] run `line`.
    ///
    /// The line is passed as one argument on purpose: it is the user's own
    /// text, quoting and all, and splitting it here would change its meaning.
    pub fn args_for(self, line: &str) -> Vec<String> {
        let flags: &[&str] = match self {
            Self::Cmd => &["/C"],
            Self::Powershell | Self::Pwsh => &["-NoProfile", "-Command"],
            Self::Bash => &["-c"],
        };
        let mut args: Vec<String> = flags.iter().map(|&flag| flag.to_owned()).collect();
        // A quoted text alone is only a text to PowerShell, `&` runs it.
        let call = matches!(self, Self::Powershell | Self::Pwsh) && starts_with_a_program(line);
        args.push(if call {
            format!("& {}", line.trim_start())
        } else {
            line.to_owned()
        });
        args
    }

    /// The spelling a `.shell` line uses.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cmd => "cmd",
            Self::Powershell => "powershell",
            Self::Pwsh => "pwsh",
            Self::Bash => "bash",
        }
    }

    /// Every shell, in declaration order.
    pub const ALL: &'static [Self] = &[Self::Cmd, Self::Powershell, Self::Pwsh, Self::Bash];
}

/// Whether the line starts with a program in double quotes. Only one named by
/// its ending counts: `"some text" | Set-Clipboard` is a line of its own.
fn starts_with_a_program(line: &str) -> bool {
    let Some((quoted, rest)) = line
        .trim_start()
        .strip_prefix('"')
        .and_then(|line| line.split_once('"'))
    else {
        return false;
    };
    let quoted = quoted.to_ascii_lowercase();
    (rest.is_empty() || rest.starts_with(char::is_whitespace))
        && [".exe", ".com", ".cmd", ".bat", ".ps1"]
            .iter()
            .any(|ending| quoted.ends_with(ending))
}

impl std::fmt::Display for Shell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Shell {
    /// A sentence naming the shells that would have worked.
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|shell| shell.as_str().eq_ignore_ascii_case(s))
            .ok_or_else(|| format!("`{s}` is not a shell, expected cmd, powershell, pwsh or bash"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_shells_get_their_command_line_verbatim() {
        // Quoting this text would be the caller's undoing: cmd applies its own
        // rules and a redirect into a quoted path is the case that shows it.
        let line = r#"echo ran > "C:\a b\c.txt""#;
        assert_eq!(
            Shell::Cmd.raw_tail(line).unwrap(),
            format!(r#"/S /C "{line}""#)
        );
        // bash and both PowerShells take an argument vector like any other program.
        assert_eq!(Shell::Pwsh.raw_tail(line), None);
        assert_eq!(Shell::Powershell.raw_tail(line), None);
        assert_eq!(Shell::Bash.raw_tail(line), None);
        assert_eq!(
            Shell::Bash.args_for(line),
            vec!["-c".to_owned(), line.to_owned()]
        );
    }

    #[test]
    fn a_quoted_program_is_run_by_powershell_and_not_printed() {
        for shell in [Shell::Powershell, Shell::Pwsh] {
            let passed = |line: &str| shell.args_for(line).pop().unwrap();
            for line in [
                r#""C:\Tools\app.exe" --new"#,
                r#""C:\Program Files\App\App.EXE""#,
                r#""$env:LOCALAPPDATA\app\run.ps1" "a b""#,
            ] {
                assert_eq!(passed(line), format!("& {line}"));
            }
            assert_eq!(passed(r#"  "C:\a.cmd" x"#), r#"& "C:\a.cmd" x"#);
            for line in [
                r#""some text" | Set-Clipboard"#,
                r#""C:\a.exe".Length"#,
                r#"& "C:\a.exe" x"#,
                r#"start "C:\a.exe""#,
                r#""C:\a.exe"#,
                "wt",
                "",
            ] {
                assert_eq!(passed(line), line);
            }
        }
        // bash runs a quoted program as it is.
        let line = r#""/c/a b/app.exe" x"#;
        assert_eq!(Shell::Bash.args_for(line)[1], line);
    }

    #[test]
    fn a_cmd_line_that_starts_with_a_quote_keeps_every_quote() {
        // Bare after /C, cmd drops this line's first and last quote and looks
        // for a program named `C:\a`. After /S it drops only the outer pair.
        let line = r#""C:\a b\app.exe" --open "C:\c d\e.txt""#;
        assert_eq!(
            Shell::Cmd.raw_tail(line).unwrap(),
            format!(r#"/S /C "{line}""#)
        );
        assert_eq!(
            Shell::Cmd.raw_tail("start wt").unwrap(),
            r#"/S /C "start wt""#
        );
    }
}
