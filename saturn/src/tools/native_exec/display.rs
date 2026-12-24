//! Accident guard for literal launches, not shell evaluation or isolation.

const BLOCKED: &str = "Unsafe native Xvfb launch. Prefer headless mode or an authenticated \
    xvfb-run -a starting at 99 or higher, TCP disabled. Avoid -displayfd, -nolock, -d and AUTO_DISPLAY.";

fn high(number: &str) -> bool {
    number.bytes().all(|b| b.is_ascii_digit()) && number.parse::<i32>().is_ok_and(|n| n >= 99)
}

fn safe_server_arg(arg: &str) -> bool {
    if let Some(number) = arg.strip_prefix(':') {
        return high(number);
    }
    !matches!(
        arg.split('=').next(),
        Some("-displayfd" | "-nolock" | "-ac" | "-listen")
    )
}

fn valid_auth(path: &str) -> bool {
    !path.is_empty() && path != "/dev/null" && !path.contains(char::is_whitespace)
}

// getopt stops at the client; a value-taking option ends its short cluster.
fn wrapper_client<'a>(mut args: &'a [&'a str]) -> Result<&'a [&'a str], String> {
    let mut auto = false;
    while let Some((&arg, rest)) = args.split_first() {
        if arg == "--" {
            args = rest;
            break;
        }
        let Some(flags) = arg.strip_prefix('-') else {
            break;
        };
        args = rest;
        let (option, attached) = if let Some(long) = flags.strip_prefix('-') {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(k, v)| (k, Some(v)));
            let option = match name {
                "auto-servernum" => {
                    auto = true;
                    continue;
                }
                "server-num" => 'n',
                "server-args" => 's',
                "auth-file" => 'f',
                "error-file" | "xauth-protocol" | "wait" => 'e',
                _ => return Err(BLOCKED.into()),
            };
            (option, value)
        } else {
            auto |= flags.starts_with('a');
            let flags = flags.trim_start_matches('a');
            let Some(option) = flags.chars().next() else {
                continue;
            };
            if !matches!(option, 'n' | 's' | 'f' | 'e' | 'p' | 'w') {
                return Err(BLOCKED.into());
            }
            (option, (flags.len() > 1).then(|| &flags[1..]))
        };
        let value = if let Some(value) = attached {
            value
        } else {
            let (&value, tail) = args.split_first().ok_or(BLOCKED)?;
            args = tail;
            value
        };
        let safe = match option {
            'n' => high(value),
            's' => {
                !value.contains(['$', '`', '*', '?', '['])
                    && value
                        .split_ascii_whitespace()
                        .all(|arg| safe_server_arg(arg) && arg != "-auth" && !arg.starts_with(':'))
            }
            // Some wrappers expand the auth path unquoted on the server line.
            'f' => valid_auth(value),
            _ => true,
        };
        if !safe {
            return Err(BLOCKED.into());
        }
    }
    if !auto {
        return Err(BLOCKED.into());
    }
    Ok(args)
}

fn enables_auto_display(arg: &str) -> bool {
    arg.strip_prefix("AUTO_DISPLAY=")
        .is_some_and(|value| !value.is_empty())
}

pub(crate) fn check_program(
    program: &str,
    args: &[String],
    auto_display: bool,
) -> Result<(), String> {
    check_words(
        program,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        0,
        auto_display,
    )
}

fn check_words<'a>(
    mut program: &'a str,
    mut args: &'a [&'a str],
    depth: usize,
    mut auto_display: bool,
) -> Result<(), String> {
    loop {
        let name = program.rsplit('/').next().unwrap_or_default();
        match name {
            "Xvfb" => {
                if matches!(args, ["-help" | "--help" | "-version" | "--version"]) {
                    return Ok(());
                }
                if !args.first().is_some_and(|arg| arg.starts_with(':'))
                    || !args.iter().all(|arg| safe_server_arg(arg))
                    || args.iter().enumerate().any(|(i, arg)| {
                        *arg == "-auth" && !args.get(i + 1).is_some_and(|path| valid_auth(path))
                    })
                {
                    return Err(BLOCKED.into());
                }
                return Ok(());
            }
            "xvfb-run" if matches!(args, ["-h" | "--help"]) => return Ok(()),
            "xvfb-run" if auto_display => return Err(BLOCKED.into()),
            "xvfb-run" => args = wrapper_client(args)?,
            "bash" | "sh" | "dash" | "zsh" | "ksh" => {
                let mut flags = args.iter();
                while let Some(&arg) = flags.next() {
                    if !arg.starts_with(['-', '+']) || arg == "--" {
                        break;
                    }
                    if arg.starts_with("--") {
                        if matches!(arg, "--rcfile" | "--init-file") {
                            flags.next();
                        }
                        continue;
                    }
                    if arg.ends_with(['o', 'O']) {
                        flags.next();
                    }
                    if arg.contains('c') {
                        if let Some(script) = flags.next() {
                            return shell(script, depth + 1, auto_display);
                        }
                        break;
                    }
                }
                return Ok(());
            }
            "exec" | "env" | "sudo" | "nohup" | "time" | "nice" | "command" | "builtin"
            | "timeout" | "dbus-run-session" => {
                while let Some((&arg, rest)) = args.split_first() {
                    if arg == "--" {
                        args = rest;
                        break;
                    }
                    if !arg.starts_with('-') {
                        break;
                    }
                    if name == "command" && arg.contains(['v', 'V']) {
                        return Ok(());
                    }
                    args = match (name, arg) {
                        ("env", "-u" | "--unset" | "-C" | "--chdir" | "-a" | "--argv0")
                        | ("dbus-run-session", "--dbus-daemon" | "--config-file")
                        | ("sudo", "-u" | "--user" | "-g" | "--group" | "-D" | "--chdir")
                        | ("exec", "-a")
                        | ("nice", "-n" | "--adjustment")
                        | ("time", "-f" | "--format" | "-o" | "--output")
                        | ("timeout", "-k" | "--kill-after" | "-s" | "--signal") => {
                            rest.get(1..).unwrap_or_default()
                        }
                        _ => rest,
                    };
                }
                if name == "timeout" {
                    args = args.get(1..).unwrap_or_default();
                }
                if matches!(name, "env" | "sudo") {
                    while args.first().is_some_and(|arg| arg.contains('=')) {
                        auto_display |= enables_auto_display(args[0]);
                        args = &args[1..];
                    }
                }
            }
            _ => return Ok(()),
        }
        let Some((&next, rest)) = args.split_first() else {
            return Ok(());
        };
        program = next;
        args = rest;
    }
}

pub(crate) fn check_shell(command: &str, auto_display: bool) -> Result<(), String> {
    shell(command, 0, auto_display)
}

fn shell(command: &str, depth: usize, mut auto_display: bool) -> Result<(), String> {
    if !command.contains("Xvfb") && !command.contains("xvfb-run") {
        return Ok(());
    }
    if depth > 8 {
        return Err(BLOCKED.into());
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .map_err(|e| e.to_string())?;
    let tree = parser.parse(command, None).ok_or(BLOCKED)?;
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if cursor.depth() > 256 {
            return Err(BLOCKED.into());
        }
        // Visit the name after any assignments; don't try to evaluate shell scope.
        if node.kind() == "declaration_command" {
            auto_display |= node
                .named_children(&mut node.walk())
                .any(|arg| enables_auto_display(&unquote(&command[arg.byte_range()])));
        } else if node.kind() == "variable_assignment" {
            auto_display |= enables_auto_display(&unquote(&command[node.byte_range()]));
        }
        if node.kind() == "command_name" {
            let head = node;
            if let Some(node) = head.parent() {
                let word = |node: tree_sitter::Node| unquote(&command[node.byte_range()]);
                let mut args: Vec<_> = node
                    .children_by_field_name("argument", &mut node.walk())
                    .map(word)
                    .collect();
                // Bash grammar groups trailing arguments with redirect targets.
                if let Some(stmt) = node.parent().filter(|n| n.kind() == "redirected_statement") {
                    for redirect in stmt.children_by_field_name("redirect", &mut stmt.walk()) {
                        args.extend(
                            redirect
                                .children_by_field_name("destination", &mut redirect.walk())
                                .skip(1)
                                .map(word),
                        );
                    }
                }
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                check_words(&word(head), &args, depth, auto_display)?;
            }
        }
        if !cursor.goto_first_child() {
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return Ok(());
                }
            }
        }
    }
}

fn unquote(word: &str) -> String {
    let mut value = String::new();
    let mut quote = None;
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' if quote.is_none() => quote = Some(c),
            _ if quote == Some(c) => quote = None,
            '\\' if quote != Some('\'') => {
                if let Some(next) = chars.next().filter(|&c| c != '\n') {
                    if quote.is_some() && !matches!(next, '$' | '`' | '"' | '\\') {
                        value.push('\\');
                    }
                    value.push(next);
                }
            }
            _ => value.push(c),
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn rejects_direct_unsafe_launches() {
        for cmd in [
            "Xvfb",
            "Xvfb -screen 0 1280x720x24",
            "Xvfb -auth :99",
            "Xvfb :0.0",
            "Xvfb :99 :2",
            "Xvfb :4294967296",
            "Xvfb :99 -displayfd 1",
            "Xvfb :99 -nolock",
            "Xvfb :99 >/dev/null -displayfd 3",
            "xvfb-run -a 2>&1 -d test",
            "echo $(Xvfb :0)",
            "xvfb-run test",
            "xvfb-run -n 199 test",
            "xvfb-run -a -d test",
            "xvfb-run -a --auth-file=/dev/null test",
            "xvfb-run -a -s '-auth /dev/null' test",
            "xvfb-run -a -s \"$ARGS\" test",
            "Xvfb :99 -auth /dev/null",
            "sudo -u user /bin/Xvfb :0",
            "dbus-run-session -- xvfb-run -ad test",
            "env -a test Xvfb :0",
            "bash -o pipefail -c 'Xvfb :0'",
            "bash -euo pipefail -c 'Xvfb :0'",
            r#"export "AUTO_DISPLAY=1"; xvfb-run -a test"#,
            "export 'AUTO_DISPLAY=0'; xvfb-run -a test",
            "env AUTO_DISPLAY=0 xvfb-run -a test",
            "AUTO_DISPLAY=yes xvfb-run -a test",
            "export AUTO_DISPLAY=1; bash -c 'xvfb-run -a test'",
            "xvfb-run -ad test",
            "xvfb-run -a --auto-display test",
            "xvfb-run -a --auto-d test",
            "xvfb-run -a --server-num=0 test",
            "xvfb-run -an 98 test",
            "xvfb-run -a --server-num $N test",
            "xvfb-run -as'-screen 0 1280x720x24 -displayfd 3' test",
            "xvfb-run -a -s ':0' test",
            "xvfb-run -a --server-args='-nolock' test",
            "xvfb-run -al test",
            "xvfb-run -a --listen-tcp test",
            "xvfb-run -a -s '-ac' test",
            "Xvfb :99 -listen tcp",
            "xvfb-run -a -- env FOO=one Xvfb :0",
        ] {
            assert!(check_shell(cmd, false).is_err(), "{cmd}");
        }
    }

    #[test]
    fn checks_command_positions_only() {
        for cmd in [
            "true && env -u DISPLAY A=1 /usr/bin/Xvfb :1 &",
            "echo ok; FOO=foo exec '/bin/xvfb-run' -d test",
            "bash -lc 'Xvfb :0'",
            "(command -- Xvfb :0)",
            "echo hi | timeout 5 nice -n 1 Xvfb",
            "true\nnohup Xvfb >/dev/null 2>&1",
            "Xvfb :99 \\\n -nolock",
        ] {
            assert!(check_shell(cmd, false).is_err(), "{cmd}");
        }
        for cmd in [
            "command -v Xvfb",
            "dbus-run-session -- xvfb-run -a test",
            "env -a Xvfb echo hello",
            "bash -o pipefail -c 'printf Xvfb'",
            "xvfb-run --help",
            "AUTO_DISPLAY= xvfb-run -n 199 -a test",
            "echo AUTO_DISPLAY=1; xvfb-run -a test",
            "echo Xvfb -displayfd 3",
            "printf '%s' 'foo; Xvfb :0'",
            "# Xvfb :1\ntrue",
            "cat <<'EOF'\nXvfb -displayfd 1\nxvfb-run -d test\nEOF\n",
            "xvfb-run -a test -d --server-num=0",
            "xvfb-run --auto-servernum --server-num 100 --server-args='-screen 0 1280x720x24 -nolisten tcp' -- test",
            "Xvfb :100 -auth /tmp/cookie -nolisten tcp",
            "Xvfb -help",
        ] {
            assert!(check_shell(cmd, false).is_ok(), "{cmd}");
        }
    }

    #[test]
    fn inherited_auto_display_overrides_wrapper_selection() {
        assert!(check_shell("xvfb-run -a test", true).is_err());
        assert!(check_program("xvfb-run", &["-a".into(), "test".into()], true).is_err());
        assert!(check_shell("echo xvfb-run -a test", true).is_ok());
    }

    proptest! {
        #[test]
        fn display_floor_matches_for_shell_and_argv(n in 0u16..500, leading in 0usize..4) {
            let num = format!("{}{n}", "0".repeat(leading));
            prop_assert_eq!(check_shell(&format!("xvfb-run -a --server-num={num} test"), false).is_ok(), n >= 99);
            for (program, arg) in [
                ("/usr/bin/Xvfb", format!(":{num}")),
                ("xvfb-run", format!("-an{num}")),
            ] {
                prop_assert_eq!(check_shell(&format!("env TEST=1 {program} '{arg}'"), false).is_ok(), n >= 99);
                prop_assert_eq!(check_program(program, &[arg], false).is_ok(), n >= 99);
            }
        }
    }
}
