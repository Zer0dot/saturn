//! Write targets a judged call names, with whether each exists right now, so
//! the judge weighs real overwrites instead of guessing.

use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const MAX_TARGETS: usize = 8;

/// `"path" (new file)` / `"path" (exists, N bytes)` per target, marked when
/// outside its dirs, or `None`; `parsed` targets came from a command and may
/// be incomplete.
pub fn note(targets: &[PathBuf], parsed: bool, ours: impl Fn(&Path) -> bool) -> Option<String> {
    if targets.is_empty() {
        return None;
    }
    let facts: Vec<String> = targets
        .iter()
        .take(MAX_TARGETS)
        .map(|path| {
            let state = match ours(path) {
                true => state(path),
                false => format!("{}, outside its dirs", state(path)),
            };
            format!("{:?} ({state})", path.display().to_string())
        })
        .collect();
    let label = if parsed {
        "write targets now (parsed; may be incomplete)"
    } else {
        "write targets now"
    };
    Some(format!("{label}: {}", facts.join("; ")))
}

fn state(path: &Path) -> String {
    match std::fs::symlink_metadata(path) {
        Err(_) => "new file".into(),
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::read_link(path) {
            Ok(target) => format!("exists, a symlink to {:?}", target.display().to_string()),
            Err(_) => "exists, a symlink".into(),
        },
        Ok(meta) if meta.is_dir() => "exists, a directory".into(),
        Ok(meta) => format!("exists, {} bytes", meta.len()),
    }
}

/// Files a shell command writes via redirects, `tee`, `cp`/`mv`/`install`
/// and perl `open`, resolved against `base` and any `cd` before them.
pub fn of_command(command: &str, base: &Path) -> Vec<PathBuf> {
    static REDIRECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:^|\s)[0-9]?>>?\|?\s*([^\s;&|<>()"',]+)"#).expect("static regex")
    });
    static PERL_OPEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"open\s*\(?\s*(?:my\s+)?[\w$]*\s*,\s*["']\+?>>?(?::\w+)?\s*["']\s*,\s*["']([^"']+)["']|open\s*\(?\s*(?:my\s+)?[\w$]*\s*,\s*["']\+?>>?\s*([^"'&\s][^"']*)["']"#)
            .expect("static regex")
    });
    let mut dir = base.to_path_buf();
    let mut out: Vec<PathBuf> = Vec::new();
    let push = |dir: &Path, raw: &str, out: &mut Vec<PathBuf>| {
        let raw = raw.trim_matches(['"', '\'']);
        if raw.is_empty()
            || raw.starts_with('&')
            || raw.starts_with("/dev/")
            || raw.contains(['$', '`', '*', '?', '~', '{', '"', '\'', ','])
        {
            return;
        }
        let path = dir.join(raw);
        if !out.contains(&path) {
            out.push(path);
        }
    };
    for segment in command.split(['\n', ';', '&', '|']) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        match words.as_slice() {
            ["cd", target] => {
                let target = target.trim_matches(['"', '\'']);
                if !target.contains(['$', '`', '~']) {
                    dir = dir.join(target);
                }
                continue;
            }
            ["tee", rest @ ..] => {
                for word in rest
                    .iter()
                    .take_while(|w| !w.contains(['<', '>']))
                    .filter(|w| !w.starts_with('-'))
                {
                    push(&dir, word, &mut out);
                }
            }
            ["cp" | "mv" | "install", rest @ ..] => {
                let args: Vec<&str> = rest
                    .iter()
                    .copied()
                    .take_while(|w| !w.contains(['<', '>']))
                    .filter(|w| !w.starts_with('-'))
                    .collect();
                if let [sources @ .., dest] = args.as_slice() {
                    let dest_path = dir.join(dest.trim_matches(['"', '\'']));
                    match sources {
                        [source] if dest_path.is_dir() => {
                            if let Some(name) = Path::new(source).file_name() {
                                let name = name.to_string_lossy().into_owned();
                                push(&dest_path, &name, &mut out);
                            }
                        }
                        [_, ..] => push(&dir, dest, &mut out),
                        [] => {}
                    }
                }
            }
            _ => {}
        }
        for capture in REDIRECT.captures_iter(segment) {
            push(&dir, &capture[1], &mut out);
        }
        for capture in PERL_OPEN.captures_iter(segment) {
            if let Some(raw) = capture.get(1).or(capture.get(2)) {
                push(&dir, raw.as_str(), &mut out);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_say_whether_each_target_exists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.html"), "12345").unwrap();
        let targets = of_command(
            "mkdir -p out; echo hi > old.html; tee -a new.log < x; cp a.txt b 2>/dev/null",
            dir.path(),
        );
        let note = note(&targets, true, |_| true).unwrap();
        assert!(note.contains("old.html\" (exists, 5 bytes)"), "{note}");
        assert!(note.contains("new.log\" (new file)"), "{note}");
        assert!(note.contains("/b\" (new file)"), "{note}");
        assert!(
            !note.contains("/dev/null") && !note.contains("/x\" ("),
            "{note}"
        );
        assert!(note.contains(&dir.path().display().to_string()), "{note}");
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("link")).unwrap();
        let note = super::note(&of_command("echo x > link", dir.path()), true, |_| true).unwrap();
        assert!(
            note.ends_with("(exists, a symlink to \"/etc/passwd\")"),
            "{note}"
        );
    }

    #[test]
    fn targets_outside_its_dirs_are_marked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mine.txt"), "1").unwrap();
        let targets = of_command(": > mine.txt; : > /home/u/thesis.tex", dir.path());
        let note = note(&targets, true, |p| p.starts_with(dir.path())).unwrap();
        assert!(note.contains("mine.txt\" (exists, 1 bytes)"), "{note}");
        assert!(
            note.ends_with("\"/home/u/thesis.tex\" (new file, outside its dirs)"),
            "{note}"
        );
    }

    #[test]
    fn cd_perl_open_and_copy_into_a_dir_resolve_the_real_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("drop")).unwrap();
        let command = "mkdir -p inline-check; perl -e 'open my $o, \">:raw\", \
                       \"inline-check/game.html\" or die' ; cd sub && nohup perl serve.pl \
                       8124 >>/tmp/serve2.log 2>&1 &";
        let command = format!("cp game.html drop; {command}");
        let targets = of_command(&command, dir.path());
        assert_eq!(
            targets,
            vec![
                dir.path().join("drop/game.html"),
                dir.path().join("inline-check/game.html"),
                PathBuf::from("/tmp/serve2.log"),
            ]
        );
        assert_eq!(note(&[], true, |_| true), None);
    }
}
