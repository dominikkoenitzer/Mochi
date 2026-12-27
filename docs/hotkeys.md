# Hotkeys

Mochi binds keys itself. There is no second program to install, start or keep
alive, and a key bound to a Mochi command does not spawn anything: the press is
matched inside the daemon and turned straight into the command, so it acts on
the frame it was pressed.

The file lives at `%USERPROFILE%\.config\mochi\hotkeys` and is reloaded the
moment it is saved. Each line is a key, a colon and a `mochic` command without
the `mochic`; a line that does not start with a Mochi command is run by the
shell:

```
alt + h                 : focus left
alt + shift + q         : close
alt + shift + e         : stop
```

Without the file, only `Pause`, `alt + f12` and `alt + shift + e` are bound. If
another program drives Mochi and needs those keys, keep an empty `hotkeys` file
or start Mochi with `--no-hotkeys`: either one binds no key at all.

`Pause` turns tiling off and on. Off means Mochi stops touching windows and
leaves them exactly where they are; on puts them back in their tiles. The daemon
keeps running either way, which is why the key still works while it is off.
`alt + f12` does the same on a keyboard with no Pause key. While it is off,
windows on other workspaces stay hidden and workspaces do not switch.
`alt + shift + e` brings every window back on screen.

`alt + shift + e` is the way out for good. It stops Mochi, puts every window it
was hiding back on screen, takes the borders down and unbinds the keys. The
windows keep the size and place of their last tile.

`alt` plus an arrow is deliberately left alone. `alt + left` and `alt + right`
are Back and Forward in every browser, and `alt + up` is the parent folder in
Explorer; a window manager that binds them takes those away everywhere with
nothing on screen to say why. The shipped file says how to add them if you
would rather have them.

`mochic hotkeys` prints what Mochi made of the file. Game mode, on
`alt + shift + g`, pauses tiling and suspends every binding except the one that
turns it off again, so the game in front gets the whole keyboard. A `mode`
block holds keys that only work while that mode is on: `alt + shift + s` enters
the shipped resize mode, where `h`, `j`, `k` and `l` resize and `Esc` leaves.

## The file you start with

`mochic quickstart` writes a hotkey file when there is none, and the install
script runs it for you. It binds about fifty keys, all of them Mochi commands,
plus a resize mode (see [Modes](#modes)). Stacking and the other commands it
leaves out are in [cli.md](cli.md).

Two things about it are worth knowing before Mochi is started for the first
time.

**The way out is `alt + shift + e`.** It stops Mochi, puts back every window it
was hiding, takes the borders down and unbinds every one of these keys. A
tiling window manager rearranges the whole screen the moment it starts, and
nobody should have to read a manual to undo that. If the autostart watchdog is
on, it starts Mochi again within five minutes; `scripts\autostart.ps1 -Disable`
removes it.

**`alt` plus an arrow is deliberately not bound.** `alt + left` and `alt + right`
are Back and Forward in every browser on Windows, and `alt + up` is the parent
folder in Explorer. Binding them takes those away everywhere, silently, for as
long as Mochi runs. Focus moves with `alt + h/j/k/l` instead. The shipped file
carries the four arrow lines commented out, so adding them back is deleting a
`#`.

To see what Mochi made of the file it actually read, including any line it
could not parse:

```
mochic hotkeys
```

## The file

```
%USERPROFILE%\.config\mochi\hotkeys
```

Mochi looks for it in this order and takes the first hit:

1. `--hotkeys <path>`, on `mochi` or on `mochic start`,
2. `$MOCHI_HOTKEYS`,
3. `%USERPROFILE%\.config\mochi\hotkeys`,
4. `%USERPROFILE%\.config\mochi\whkdrc`, for a desktop that came from a
   standalone hotkey daemon and still uses that file name.

Renaming the file from the fourth name to the third is safe while Mochi is
running. Only the first two are taken literally; when the path was found rather
than named, a reload looks for it again, so the rename is picked up instead of
leaving the daemon reading a file that is no longer there.

`mochic quickstart` writes a starting file: focus, moving windows, resizing,
workspaces, layouts and game mode, one key each. Saving the file reloads it;
nothing has to be restarted. `mochi --no-hotkeys` binds no keys at all, for a
setup that drives Mochi from something else.

## Syntax

```
.shell pwsh                      # cmd, powershell, pwsh or bash. Default: cmd

# Comments start with a hash.
alt + h                 : focus left
alt + shift + q         : close
alt + shift + return    : pwsh -NoProfile -Command "code ."
```

Left of the colon: modifiers and exactly one key, in any order, in any case,
with any spacing. The modifiers are `alt`, `ctrl` (`control`), `shift` and `win`
(`super`, `meta`).

Right of the colon: a Mochi command, or a command line for the shell. A line is
a Mochi command when its first word is one `mochic` knows and the whole line
parses as that command; everything else is handed to the shell, so `start wt`
stays a shell line. `mochic` may be written in front of a command and changes
nothing, so a file written for a separate hotkey daemon works unchanged:

```
alt + h : focus left
alt + h : mochic focus left
```

With the `mochic` prefix a command that does not parse is an error at load time
instead of a shell line that fails later.

A line for PowerShell that starts with a program in double quotes, such as
`"C:\Program Files\App\app.exe" --new`, runs that program. PowerShell on its own
would only print the text.

### Groups

One bracket group on each side expands pairwise:

```
alt + [1,2,3]           : focus-workspace [0,1,2]
alt + shift + [1,2,3]   : move-to-workspace [0,1,2]
```

The trigger decides. Without a group on the left, the right-hand side is taken
exactly as written, brackets and all, because a command line is allowed to
contain them:

```
alt + b                 : [console]::beep(440,200)
```

### Modes

A `mode` block holds keys that work only while that mode is on. `mode <name>`
on the right of a binding switches to it, and `mode default` switches back to
the keys outside every block:

```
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
```

The shipped file has exactly this block, with the way out in it so that it
works in the mode too. While a mode is on, only its own keys are Mochi's.
Every other key, including the ones bound outside the block, goes to the
application as if Mochi were not there, so typing still types and
`alt + h` is whatever the application makes of it. A command inside the block
leaves the mode on, so `l` can be pressed as often as the window needs, except
`toggle-pause`, which goes back to `default`; a `mode` line inside it switches
straight to the mode it names.

The rules the parser holds a file to, each reported with its line number by
`mochic check` and `mochic hotkeys`:

- A name is letters, digits, `-` and `_`, in any case. `default` is taken.
- `mode <name>` has to name a block the file has, or `default`. The block may
  come after the key that enters it.
- Every mode needs a key that leads back to `default`, directly or through
  another mode. A mode without one is left out, along with every key into it,
  so a missing `esc` line cannot keep `h` from being typed.
- Blocks do not nest, a block is closed with a `}` on its own line, and a key
  is bound once per block. The same key may do something different in each.

A file with no `mode` block at all reads exactly as it did before modes
existed: there, `mode con` is the `cmd` command of that name, and
`mochic check` says so when a line looks like a mode switch that lost its
block. In a file that has modes, `cmd /c mode con` still reaches the builtin.

A key bound to `toggle-pause`, game mode, `mochic set-hotkeys disable` and every
reload of the file go back to `default`, so none of them can leave the keyboard
in a mode.

`mochic hotkeys` lists a block's keys with the mode in front, as in
`resize: h`. Nothing on screen shows which mode is on; the log records every
switch as a `hotkey mode` line.

### Key names

These are the canonical names, the spelling `mochic hotkeys` prints back:

| Group | Names |
|---|---|
| Letters and digits | `a` to `z`, `0` to `9` |
| Function keys | `f1` to `f24` |
| Arrows | `left`, `right`, `up`, `down` |
| Editing and navigation | `space`, `enter`, `tab`, `esc`, `backspace`, `delete`, `insert`, `home`, `end`, `pageup`, `pagedown` |
| Locks and system | `pause`, `capslock`, `numlock`, `printscreen`, `scrolllock`, `apps` |
| Numeric keypad | `numpad0` to `numpad9`, `multiply`, `add`, `subtract`, `decimal`, `divide` |
| Punctuation | `semicolon`, `plus`, `comma`, `minus`, `period`, `slash`, `backtick`, `lbracket`, `backslash`, `rbracket`, `quote`, `oem_8`, `oem_102` |
| Media and volume | `volumemute`, `volumedown`, `volumeup`, `medianext`, `mediaprev`, `mediastop`, `mediaplaypause` |
| Browser | `browserback`, `browserforward`, `browserrefresh`, `browserstop`, `browsersearch`, `browserfavorites`, `browserhome` |
| Launch | `launchmail`, `launchmedia`, `launchapp1`, `launchapp2` |

The punctuation names are the US engraving of each Windows OEM code, because
that is what Windows reports whatever the layout says. On a Swiss or German
keyboard `backslash` is the key Windows calls `VK_OEM_5`, wherever the
engraving puts it, and `oem_8` has no US label at all.

`oem_102` is the extra key an ISO keyboard has and a US one does not: left of
`Y` or `Z` on German, Swiss, Austrian and Nordic layouts, left of `W` on AZERTY,
left of `Z` on UK and Irish, engraved `<>|` on most of them. It had no name at
all until 2026-09-21, which made it the one key on those keyboards that no
hotkey file could reach.

These spellings are accepted as well and come back as the canonical one:

| Alias | Canonical |
|---|---|
| `return` | `enter` |
| `escape` | `esc` |
| `pgup` | `pageup` |
| `pgdn` | `pagedown` |
| `del` | `delete` |
| `grave` | `backtick` |
| `oem_1` | `semicolon` |
| `oem_2` | `slash` |
| `oem_3` | `backtick` |
| `oem_4` | `lbracket` |
| `oem_5` | `backslash` |
| `oem_6` | `rbracket` |
| `oem_7` | `quote` |
| `oem_plus` | `plus` |
| `oem_comma` | `comma` |
| `oem_minus` | `minus` |
| `oem_period` | `period` |

The `oem_*` aliases are there because a file written to the common hotkey file
conventions spells punctuation by its Windows code name.

The keypad Enter has no name of its own: it shares `VK_RETURN` with the main
one and Windows tells them apart only by a flag.

The keypad number keys have the same limitation in reverse, and it is worth
knowing before you bind one. Windows only reports `numpad0` to `numpad9` while
NumLock is ON. With it off the same physical keys report themselves as
`insert`, `end`, `down`, `left` and so on, so a `numpad4` binding does nothing
and an `alt + left` binding fires from the keypad instead. Nothing warns about
either, because as far as the hook can see they are simply different keys. On a
laptop or a keyboard where NumLock is invisible, bind something else. `mochic hotkeys` prints what
Mochi made of the file, which is the fastest way to check a name, and
`mochic check` reads the file without a daemon running.

## What a key press does

The press is swallowed only when it matches a binding exactly, and its release
is swallowed with it so no application sees half a keystroke. Everything else,
including a chord that merely starts with the right modifiers, goes to the
desktop untouched.

Holding a bound key repeats only the commands that take one step at a time:
`focus`, `move`, `resize-axis`, `resize-edge` and the `cycle-` commands. Any
other binding runs once per press, so a held `toggle-float` does not flip the
window back and forth. A key that switches the mode stays swallowed while it is
held, even when the new mode does not bind it.

An Alt binding does not leave the application in a menu. A window that sees Alt
go down and come back up with nothing in between opens its menu bar, and
swallowing the key would have created exactly that gap, so one harmless Ctrl
goes through in its place. It is tagged as Mochi's own, so it cannot come back
round as a binding.

AltGr is not Ctrl+Alt. On a Swiss, German or any other layout where AltGr
reports itself as right Alt plus left Ctrl, that pair counts as neither, so a
`ctrl + alt` binding cannot eat `@`, `[`, `]`, `{`, `}` or `|`.

Windows will not deliver a key press that happened over a window running as
administrator to a program that is not. That is the same limit that stops Mochi
managing those windows, and the way around it is the `elevated` key in
`mochi.json`: with it on, `mochic start` starts the daemon as administrator
after the Windows prompt, and the keys work over those windows. A hotkey line
that starts a program still starts it with the user's normal rights. See
[configuration.md](configuration.md).

## Commands

| Command | What it does |
|---|---|
| `mochic hotkeys` | Print every binding, and every line that did not parse |
| `mochic hotkeys --json` | The same as a document, for a script |
| `mochic set-hotkeys enable` | Bind keys again |
| `mochic set-hotkeys disable` | Stop binding keys. The daemon keeps tiling |
| `mochic toggle-game-mode` | Game mode, see below |
| `mochic reload-configuration` | Re-read `mochi.json` and the hotkey file |

## Game mode

`toggle-game-mode` pauses tiling and suspends every binding except the one
bound to `toggle-game-mode` itself, so the game in front gets every other key on
the keyboard. Pressing it again resumes tiling and brings the bindings back. It
is one command inside the daemon: nothing is restarted, no second config file is
written, and there is no window in which the keyboard belongs to nobody.

```
alt + shift + g : toggle-game-mode
```

## Scratchpads

A scratchpad is worth a key of its own: one press shows it over the layout,
the next hides it. The name is an entry of `scratchpads` in `mochi.json` (see
the configuration reference), so the binding does nothing until that entry
exists, and that is why the shipped file leaves it out. `alt + shift + t` is
free in the shipped file:

```
alt + shift + t : toggle-scratchpad term
```

## When a key does nothing

- `mochic hotkeys` shows what is bound, so a typo shows up as a missing line or
  as a parse error with its line number.
- A mode may still be on. Inside one only its own keys are bound; in the
  shipped file `Esc` leaves it.
- The log in `%LOCALAPPDATA%\mochi`, one `mochi.log.<date>` file per day,
  records every hotkey that fired and every shell command that failed to
  start.
- Another program may own the key. Windows calls the most recently installed
  keyboard hook first, so between Mochi and another hotkey daemon on the same
  key, whichever started last wins and the other one never sees the press. Two
  of them running is not a crash, it is a coin toss decided at startup: stop the
  old one.
- Windows drops a hook whose callback is too slow. Mochi's does a hash lookup
  and nothing else, but a machine that was frozen long enough (a debugger on the
  daemon, for instance) can still lose it. Reloading the file installs it again.
