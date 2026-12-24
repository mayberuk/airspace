use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use airspace_model::{CpuList, HostFacts, MachineConfig, resolve_state_dir};
use serde_json::{Map, Value, json};

use crate::local::{config_path, read_config_text};

const PREFIX: &str = "aspc run -- ";
const MAX_INPUT: u64 = 4 << 20;

pub struct Route {
    pub enabled: bool,
    pub heavy: Vec<String>,
}

impl Route {
    fn load(get: &impl Fn(&str) -> Option<OsString>) -> Self {
        // A bad state folder pointer must not cost the hook the user's routing rules.
        let state_dir = resolve_state_dir(None, get).unwrap_or_default();
        let facts = HostFacts {
            name: String::new(),
            threads: 1,
            mem_total: 1 << 30,
            l3_cpu0: CpuList::default(),
        };
        read_config_text(&config_path(get))
            .ok()
            .and_then(|text| {
                MachineConfig::resolve_with_state_dir(text.as_deref(), &facts, &state_dir).ok()
            })
            .map_or(
                Self {
                    enabled: true,
                    heavy: Vec::new(),
                },
                |config| Self {
                    enabled: config.route.enabled,
                    heavy: config.route.heavy,
                },
            )
    }
}

/// Prints the rewrite, or nothing; whatever the input, the process exits 0, because a
/// failing hook would block the agent's command instead of merely not routing it.
pub fn pre_tool_use() {
    let mut input = String::new();
    if io::stdin()
        .take(MAX_INPUT)
        .read_to_string(&mut input)
        .is_err()
    {
        return;
    }
    let previous = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let output = panic::catch_unwind(AssertUnwindSafe(|| {
        let get = |name: &str| std::env::var_os(name);
        let env = |name: &str| get(name).and_then(|value| value.into_string().ok());
        let route = Route::load(&get);
        decide(&input, &env, &route)
    }))
    .ok()
    .flatten();
    panic::set_hook(previous);
    if let Some(output) = output {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{output}");
        let _ = stdout.flush();
    }
}

pub fn decide(input: &str, env: &impl Fn(&str) -> Option<String>, route: &Route) -> Option<String> {
    if env("AIRSPACE_NO_ROUTE").as_deref() == Some("1")
        || env("AIRSPACE_JOB_ID").is_some_and(|value| !value.is_empty())
        || !route.enabled
    {
        return None;
    }
    let Value::Object(hook) = serde_json::from_str::<Value>(input).ok()? else {
        return None;
    };
    if hook
        .get("tool_name")
        .is_some_and(|name| name.as_str() != Some("Bash"))
    {
        return None;
    }
    let Some(Value::Object(tool_input)) = hook.get("tool_input") else {
        return None;
    };
    let command = tool_input.get("command")?.as_str()?;
    let rewritten = rewrite(command, &route.heavy)?;
    let mut updated: Map<String, Value> = tool_input.clone();
    updated.insert("command".into(), Value::String(rewritten));
    Some(
        json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "updatedInput": updated,
            }
        })
        .to_string(),
    )
}

#[derive(Debug)]
enum Token {
    Word(Word),
    Redirect,
    Control(&'static str),
}

#[derive(Debug)]
struct Word {
    start: usize,
    raw: String,
    value: String,
}

impl Word {
    fn plain(&self) -> Option<&str> {
        (self.raw == self.value).then_some(self.value.as_str())
    }
}

/// `None` for anything the hook will not reason about: unbalanced quotes, command or
/// process substitution, heredocs and here-strings.
fn lex(command: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = command.char_indices().peekable();
    let mut word: Option<Word> = None;
    let finish = |word: &mut Option<Word>, tokens: &mut Vec<Token>| {
        if let Some(word) = word.take() {
            tokens.push(Token::Word(word));
        }
    };
    while let Some((index, ch)) = chars.next() {
        let next = chars.peek().map(|(_, next)| *next);
        match ch {
            ' ' | '\t' => finish(&mut word, &mut tokens),
            '\n' => {
                finish(&mut word, &mut tokens);
                tokens.push(Token::Control(";"));
            }
            '#' if word.is_none() => while chars.next_if(|(_, next)| *next != '\n').is_some() {},
            '\'' => {
                let current = word.get_or_insert_with(|| Word::at(index));
                current.raw.push(ch);
                loop {
                    let (_, inner) = chars.next()?;
                    current.raw.push(inner);
                    if inner == '\'' {
                        break;
                    }
                    current.value.push(inner);
                }
            }
            '"' => double_quoted(word.get_or_insert_with(|| Word::at(index)), &mut chars)?,
            '\\' => {
                let (_, escaped) = chars.next()?;
                if escaped == '\n' {
                    continue;
                }
                let current = word.get_or_insert_with(|| Word::at(index));
                current.raw.push(ch);
                current.raw.push(escaped);
                current.value.push(escaped);
            }
            '`' => return None,
            '$' if next == Some('(') => return None,
            '<' | '>' => {
                if next == Some('(') || (ch == '<' && next == Some('<')) {
                    return None;
                }
                if word
                    .as_ref()
                    .is_some_and(|word| word.raw.bytes().all(|byte| byte.is_ascii_digit()))
                {
                    word = None;
                }
                finish(&mut word, &mut tokens);
                chars.next_if(|(_, next)| matches!(next, '>' | '&' | '|'));
                tokens.push(Token::Redirect);
            }
            '&' => {
                finish(&mut word, &mut tokens);
                if chars.next_if(|(_, next)| *next == '&').is_some() {
                    tokens.push(Token::Control("&&"));
                } else if chars.next_if(|(_, next)| *next == '>').is_some() {
                    chars.next_if(|(_, next)| *next == '>');
                    tokens.push(Token::Redirect);
                } else {
                    tokens.push(Token::Control("&"));
                }
            }
            '|' => {
                finish(&mut word, &mut tokens);
                if chars.next_if(|(_, next)| *next == '|').is_some() {
                    tokens.push(Token::Control("||"));
                } else {
                    chars.next_if(|(_, next)| *next == '&');
                    tokens.push(Token::Control("|"));
                }
            }
            ';' | '(' | ')' => {
                finish(&mut word, &mut tokens);
                tokens.push(Token::Control(match ch {
                    ';' => ";",
                    '(' => "(",
                    _ => ")",
                }));
            }
            _ => {
                let current = word.get_or_insert_with(|| Word::at(index));
                current.raw.push(ch);
                current.value.push(ch);
            }
        }
    }
    finish(&mut word, &mut tokens);
    Some(tokens)
}

type Chars<'a> = std::iter::Peekable<std::str::CharIndices<'a>>;

/// Consumes a double-quoted string after its opening quote; `None` when it is unterminated
/// or substitutes a command.
fn double_quoted(current: &mut Word, chars: &mut Chars<'_>) -> Option<()> {
    current.raw.push('"');
    loop {
        let (_, inner) = chars.next()?;
        current.raw.push(inner);
        match inner {
            '"' => return Some(()),
            '`' => return None,
            '$' if chars.peek().is_some_and(|(_, next)| *next == '(') => return None,
            '\\' => {
                let (_, escaped) = chars.next()?;
                current.raw.push(escaped);
                if !matches!(escaped, '"' | '\\' | '$' | '`' | '\n') {
                    current.value.push('\\');
                }
                if escaped != '\n' {
                    current.value.push(escaped);
                }
            }
            _ => current.value.push(inner),
        }
    }
}

impl Word {
    fn at(start: usize) -> Self {
        Self {
            start,
            raw: String::new(),
            value: String::new(),
        }
    }
}

const KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "do", "while", "until", "!", "{",
];
const REFUSED: &[&str] = &["nohup", "setsid", "disown", "--help", "-h", "--version"];

fn rewrite(command: &str, heavy: &[String]) -> Option<String> {
    if command.contains("aspc ") {
        return None;
    }
    let tokens = lex(command)?;
    for token in &tokens {
        match token {
            Token::Control("&") => return None,
            Token::Word(word)
                if REFUSED.contains(&word.value.as_str())
                    || word.value == "AIRSPACE_NO_ROUTE=1" =>
            {
                return None;
            }
            _ => {}
        }
    }
    let mut inserts = Vec::new();
    for segment in tokens.split(|token| matches!(token, Token::Control(_))) {
        let mut words = Vec::new();
        let mut skip_target = false;
        for token in segment {
            match token {
                Token::Redirect => skip_target = true,
                Token::Word(_) if skip_target => skip_target = false,
                Token::Word(word) => words.push(word),
                Token::Control(_) => {}
            }
        }
        if let Some(index) = executable(&words)
            && is_heavy(&words[index..], heavy)
        {
            inserts.push(words[index].start);
        }
    }
    if inserts.is_empty() {
        return None;
    }
    let mut rewritten = command.to_owned();
    for start in inserts.into_iter().rev() {
        rewritten.insert_str(start, PREFIX);
    }
    Some(rewritten)
}

fn is_assignment(word: &Word) -> bool {
    let Some((name, _)) = word.raw.split_once('=') else {
        return false;
    };
    name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Index of the word that names the program, past assignments, keywords and the `env`,
/// `time`, `nice` and `timeout` wrappers with their options.
fn executable(words: &[&Word]) -> Option<usize> {
    let mut index = 0;
    loop {
        let word = words.get(index)?;
        if is_assignment(word) {
            index += 1;
            continue;
        }
        let Some(name) = word.plain() else {
            return Some(index);
        };
        index += 1;
        match name {
            _ if KEYWORDS.contains(&name) => {}
            "time" => index = skip_options(words, index, &[])?,
            "nice" => index = skip_options(words, index, &["-n", "--adjustment"])?,
            "env" => {
                if words[index..]
                    .iter()
                    .take_while(|word| word.value.starts_with('-'))
                    .any(|word| word.value.starts_with("-S") || word.value.starts_with("--split"))
                {
                    return None;
                }
                index = skip_options(words, index, &["-u", "--unset", "-C", "--chdir"])?;
            }
            "timeout" => {
                index = skip_options(words, index, &["-s", "--signal", "-k", "--kill-after"])?;
                words.get(index)?;
                index += 1;
            }
            _ => return Some(index - 1),
        }
    }
}

fn skip_options(words: &[&Word], mut index: usize, with_value: &[&str]) -> Option<usize> {
    while let Some(word) = words.get(index) {
        let value = word.value.as_str();
        if value == "--" {
            return Some(index + 1);
        }
        if !value.starts_with('-') || value == "-" {
            break;
        }
        index += 1;
        if with_value.contains(&value) {
            words.get(index)?;
            index += 1;
        }
    }
    Some(index)
}

fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_heavy(words: &[&Word], configured: &[String]) -> bool {
    let name = program_name(&words[0].value);
    let args: Vec<&str> = words[1..].iter().map(|word| word.value.as_str()).collect();
    if !configured.is_empty() {
        return configured.iter().any(|entry| {
            let mut parts = entry.split_whitespace();
            parts
                .next()
                .is_some_and(|program| program_name(program) == name)
                && parts
                    .enumerate()
                    .all(|(index, part)| args.get(index) == Some(&part))
        });
    }
    builtin_heavy(name, &args)
}

fn builtin_heavy(name: &str, args: &[&str]) -> bool {
    let first = args.first().copied().unwrap_or_default();
    let second = args.get(1).copied().unwrap_or_default();
    let script = |name: &str| name.split(':').next().unwrap_or_default().to_owned();
    match name {
        "go" => matches!(first, "test" | "build" | "vet" | "install"),
        "cargo" => {
            let sub = args
                .iter()
                .find(|arg| !arg.starts_with('+'))
                .copied()
                .unwrap_or_default();
            matches!(
                sub,
                "build" | "test" | "check" | "clippy" | "nextest" | "bench"
            )
        }
        "npm" | "pnpm" | "bun" | "yarn" => {
            first == "test"
                || (first == "run"
                    && matches!(
                        script(second).as_str(),
                        "test"
                            | "build"
                            | "lint"
                            | "typecheck"
                            | "type-check"
                            | "check"
                            | "e2e"
                            | "compile"
                    ))
        }
        "npx" | "pnpx" | "bunx" => {
            let tool = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .map(|arg| match arg.get(1..).and_then(|rest| rest.find('@')) {
                    Some(at) => &arg[..=at],
                    None => arg,
                })
                .unwrap_or_default();
            matches!(
                tool,
                "jest" | "vitest" | "tsc" | "playwright" | "eslint" | "webpack"
            )
        }
        "jest" | "vitest" | "tsc" | "pytest" | "tox" | "nox" | "make" | "gmake" | "ninja"
        | "ctest" | "mvn" | "gradle" | "gradlew" => true,
        "bazel" | "bazelisk" => {
            let command = args
                .iter()
                .find(|arg| !arg.starts_with('-'))
                .copied()
                .unwrap_or_default();
            matches!(command, "build" | "test" | "run")
        }
        "cmake" => args.contains(&"--build"),
        "meson" => matches!(first, "compile" | "test"),
        "uv" | "poetry" => first == "run" && second == "pytest",
        "docker" => first == "build" || (first == "buildx" && second == "build"),
        "bash" | "sh" => {
            let Some(path) = args.iter().find(|arg| !arg.starts_with('-')) else {
                return false;
            };
            if args
                .iter()
                .take_while(|arg| arg.starts_with('-'))
                .any(|arg| arg.contains('c'))
            {
                return false;
            }
            let path = Path::new(path);
            let file = path
                .file_name()
                .and_then(|file| file.to_str())
                .unwrap_or_default();
            let in_test_dir = path
                .parent()
                .is_some_and(|dir| dir.iter().any(|part| part == "test" || part == "tests"));
            in_test_dir
                || (file.contains("test")
                    && Path::new(file)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("sh")))
        }
        _ if name == "python" || name.starts_with("python3") => {
            first == "-m" && matches!(second, "pytest" | "unittest")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn heavy(command: &str) -> Option<String> {
        rewrite(command, &[])
    }

    #[test]
    fn inserts_before_each_heavy_executable() {
        assert_eq!(
            heavy("cd crates/x && cargo test -p y").as_deref(),
            Some("cd crates/x && aspc run -- cargo test -p y")
        );
        assert_eq!(
            heavy("go vet ./... && go test ./...").as_deref(),
            Some("aspc run -- go vet ./... && aspc run -- go test ./...")
        );
    }

    #[test]
    fn keeps_pipes_and_redirections() {
        assert_eq!(
            heavy("cargo test 2>&1 | tail -n 20").as_deref(),
            Some("aspc run -- cargo test 2>&1 | tail -n 20")
        );
        assert_eq!(
            heavy("make >build.log 2>&1").as_deref(),
            Some("aspc run -- make >build.log 2>&1")
        );
    }

    #[test]
    fn skips_wrappers_and_their_options() {
        assert_eq!(
            heavy("RUST_LOG=debug FOO='a b' cargo build").as_deref(),
            Some("RUST_LOG=debug FOO='a b' aspc run -- cargo build")
        );
        assert_eq!(
            heavy("env -u HOME X=1 time -p nice -n 5 timeout -s KILL 10m pytest -x").as_deref(),
            Some("env -u HOME X=1 time -p nice -n 5 timeout -s KILL 10m aspc run -- pytest -x")
        );
    }

    #[test]
    fn recognises_each_family() {
        for command in [
            "go install ./cmd/x",
            "cargo +nightly clippy",
            "cargo nextest run",
            "npm test",
            "pnpm run lint:fix",
            "yarn run type-check",
            "yarn test",
            "bun run e2e",
            "npx --yes vitest run",
            "bunx playwright test",
            "./gradlew assemble",
            "/usr/bin/make -j8",
            "bazel --batch test //...",
            "cmake --build build",
            "meson compile -C build",
            "python3 -m pytest tests",
            "python -m unittest",
            "uv run pytest -q",
            "poetry run pytest",
            "docker build .",
            "docker buildx build .",
            "bash scripts/tests/run.sh",
            "sh ./run_test.sh",
            "ctest",
            "tox -e py312",
            "nox -s lint",
            "go build ./...",
            "cargo check",
            "cargo bench",
            "bun test",
            "pnpm test",
            "npm run build:prod",
            "yarn run compile",
            "pnpx tsc --noEmit",
            "npx eslint .",
            "npx webpack",
            "npx jest",
            "jest --ci",
            "vitest run",
            "tsc -p .",
            "pytest",
            "gmake all",
            "ninja -C build",
            "mvn package",
            "gradle build",
            "bazelisk run //:app",
            "meson test -C build",
        ] {
            assert_eq!(
                heavy(command),
                Some(format!("{PREFIX}{command}")),
                "{command}"
            );
        }
    }

    #[test]
    fn leaves_light_commands_alone() {
        for command in [
            "ls -la",
            "cargo fmt",
            "go mod tidy",
            "npm install",
            "yarn run dev",
            "npx prettier .",
            "docker run alpine",
            "python3 script.py",
            "bash -c 'make'",
            "sh scripts/deploy.sh",
            "git commit -m 'cargo test'",
            "echo cargo test",
        ] {
            assert_eq!(heavy(command), None, "{command}");
        }
    }

    #[test]
    fn passes_through_refused_shapes() {
        for command in [
            "cargo test &",
            "nohup make",
            "setsid cargo build",
            "make; disown",
            "cargo test --help",
            "make -h",
            "cargo --version",
            "cat <<EOF | make\nx\nEOF",
            "cargo test $(cat args)",
            "make `nproc`",
            "make \"$(nproc)\"",
            "diff <(make a) b",
            "cargo test 'unbalanced",
            "cargo test \"unbalanced",
            "AIRSPACE_NO_ROUTE=1 cargo test",
            "aspc run -- cargo test",
            "env -S 'cargo test'",
        ] {
            assert_eq!(heavy(command), None, "{command}");
        }
    }

    #[test]
    fn configured_list_replaces_builtin() {
        let configured = vec!["just test".to_owned(), "cargo".to_owned()];
        assert_eq!(
            rewrite("just test && make", &configured).as_deref(),
            Some("aspc run -- just test && make")
        );
        assert_eq!(rewrite("just build", &configured), None);
        assert_eq!(
            rewrite("cargo fmt", &configured).as_deref(),
            Some("aspc run -- cargo fmt")
        );
    }

    proptest! {
        #[test]
        fn arbitrary_commands_never_panic(command in ".{0,200}") {
            let input = json!({"tool_name": "Bash", "tool_input": {"command": command}}).to_string();
            let route = Route { enabled: true, heavy: Vec::new() };
            if let Some(output) = decide(&input, &|_| None, &route) {
                prop_assert!(!output.contains("permissionDecision"));
                let value: Value = serde_json::from_str(&output).unwrap();
                let rewritten = value["hookSpecificOutput"]["updatedInput"]["command"]
                    .as_str()
                    .unwrap();
                prop_assert!(rewritten.contains(PREFIX));
            }
        }

        #[test]
        fn shell_like_commands_never_panic(
            parts in proptest::collection::vec(
                prop_oneof![
                    Just("cargo"), Just("test"), Just("&&"), Just("|"), Just("&"), Just(";"),
                    Just("'"), Just("\""), Just("\\"), Just("2>&1"), Just(">"), Just("<<"),
                    Just("$("), Just(")"), Just("("), Just("env"), Just("-u"), Just("timeout"),
                    Just("nice"), Just("-n"), Just("X=1"), Just("make"), Just("\n"), Just("#"),
                ],
                0..12,
            )
        ) {
            let command = parts.join(" ");
            let _ = rewrite(&command, &[]);
        }
    }
}
