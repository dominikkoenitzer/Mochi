// Every clone command in the docs is the README's HTTPS one, which needs no SSH key.
use std::path::Path;

#[test]
fn every_clone_command_in_the_docs_is_the_readme_one() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    let clone = |text: &str| -> Vec<String> {
        text.lines()
            .map(str::trim)
            .filter(|line| line.starts_with("git clone "))
            .map(str::to_owned)
            .collect()
    };
    let wanted = clone(&readme);
    assert_eq!(wanted.len(), 1, "the README has one clone command");
    assert!(wanted[0].contains("https://"), "{}", wanted[0]);
    let repo = wanted[0].trim_start_matches("git clone ");
    let mut checked = 0;
    for entry in std::fs::read_dir(root.join("docs")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "md") {
            for line in clone(&std::fs::read_to_string(&path).unwrap()) {
                assert!(
                    line.trim_start_matches("git clone ")
                        .trim_end_matches(".git")
                        == repo,
                    "{} clones with `{line}`, the README with `{}`",
                    path.display(),
                    wanted[0]
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "docs/import.md clones the repository");
}
