// The skill's hotkey reference names every `mochic` command a key cannot be
// bound to, and no other.
use mochi_client::cli::{command_from_args, grammar};

/// The shortest command line for `sub` the grammar accepts: its name and a
/// value for every argument it requires.
fn shortest(sub: &clap::Command) -> Vec<String> {
    let mut words = vec![sub.get_name().to_owned()];
    for arg in sub.get_arguments().filter(|arg| arg.is_required_set()) {
        let value = arg
            .get_possible_values()
            .first()
            .map_or_else(|| "1".to_owned(), |value| value.get_name().to_owned());
        if let Some(long) = arg.get_long() {
            words.push(format!("--{long}"));
        }
        words.push(value);
    }
    words
}

#[test]
fn the_skill_names_every_command_that_cannot_be_bound() {
    let mut unbindable: Vec<String> = grammar()
        .get_subcommands()
        .filter_map(|sub| {
            let words = shortest(sub);
            match command_from_args(&words) {
                Ok(_) => None,
                Err(e) if e.contains("cannot be bound to a key") => Some(sub.get_name().to_owned()),
                Err(e) => panic!("`{}` should parse: {e}", words.join(" ")),
            }
        })
        .collect();

    let doc = include_str!("../../../site/skill/mochi/references/hotkeys.md");
    let line = doc
        .lines()
        .find(|line| line.contains("cannot be bound."))
        .expect("the skill's hotkey reference says which commands cannot be bound");
    let mut documented: Vec<String> = line
        .split("cannot be bound.")
        .next()
        .unwrap_or_default()
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect();

    unbindable.sort();
    documented.sort();
    assert_eq!(documented, unbindable);
}
