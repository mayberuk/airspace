use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use airspace_model::{CpuList, HostFacts, MachineConfig, resolve_state_dir};
use serde_json::{Map, Value, json};

use crate::local::{config_path, read_config_text};

const PREFIX: &str = "aspc run -- ";
const NO_INPUT: &str = " </dev/null";
const MAX_INPUT: u64 = 4 << 20;

pub struct Route {
    pub enabled: bool,
    pub heavy: Vec<String>,
    pub extra: Vec<String>,
    pub skip: Vec<String>,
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
                    extra: Vec::new(),
                    skip: Vec::new(),
                },
                |config| Self {
                    enabled: config.route.enabled,
                    heavy: config.route.heavy,
                    extra: config.route.extra,
                    skip: config.route.skip,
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
    let rewritten = rewrite(command, route)?;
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
    Redirect {
        /// Whether it replaces stdin.
        input: bool,
    },
    Control(&'static str),
}

#[derive(Debug)]
struct Word {
    start: usize,
    /// Where it stops in the command. A line continuation is not in `raw`, so its length cannot tell.
    end: usize,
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
    let finish = |word: &mut Option<Word>, tokens: &mut Vec<Token>, end: usize| {
        if let Some(mut word) = word.take() {
            word.end = end;
            tokens.push(Token::Word(word));
        }
    };
    while let Some((index, ch)) = chars.next() {
        let next = chars.peek().map(|(_, next)| *next);
        match ch {
            ' ' | '\t' => finish(&mut word, &mut tokens, index),
            '\n' => {
                finish(&mut word, &mut tokens, index);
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
                let descriptor =
                    word.take_if(|word| word.raw.bytes().all(|byte| byte.is_ascii_digit()));
                let input = ch == '<' && descriptor.is_none_or(|word| word.raw == "0");
                finish(&mut word, &mut tokens, index);
                chars.next_if(|(_, next)| matches!(next, '>' | '&' | '|'));
                tokens.push(Token::Redirect { input });
            }
            '&' => {
                finish(&mut word, &mut tokens, index);
                if chars.next_if(|(_, next)| *next == '&').is_some() {
                    tokens.push(Token::Control("&&"));
                } else if chars.next_if(|(_, next)| *next == '>').is_some() {
                    chars.next_if(|(_, next)| *next == '>');
                    tokens.push(Token::Redirect { input: false });
                } else {
                    tokens.push(Token::Control("&"));
                }
            }
            '|' => {
                finish(&mut word, &mut tokens, index);
                if chars.next_if(|(_, next)| *next == '|').is_some() {
                    tokens.push(Token::Control("||"));
                } else {
                    chars.next_if(|(_, next)| *next == '&');
                    tokens.push(Token::Control("|"));
                }
            }
            ';' | '(' | ')' => {
                finish(&mut word, &mut tokens, index);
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
    finish(&mut word, &mut tokens, command.len());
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
            end: start,
            raw: String::new(),
            value: String::new(),
        }
    }
}

const KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "do", "while", "until", "!", "{",
];
const REFUSED: &[&str] = &["nohup", "setsid", "disown", "--help", "-h", "--version"];

fn rewrite(command: &str, route: &Route) -> Option<String> {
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
    let commands = commands(&tokens);
    let whole = expansions_are_whole(command);
    let mut inserts = Vec::new();
    for (index, part) in commands.iter().enumerate() {
        if let Some(at) = executable(&part.words)
            && is_heavy(&part.words[at..], route)
        {
            inserts.push((part.words[at].start, PREFIX));
            // `(` right behind a word continues it, as in `tests/(unit|e2e)`.
            let cut = command[part.end..]
                .trim_start_matches([' ', '\t'])
                .starts_with('(');
            if whole && !cut && takes_loop_input(&commands, index) {
                inserts.push((part.end, NO_INPUT));
            }
        }
    }
    if inserts.is_empty() {
        return None;
    }
    let mut rewritten = command.to_owned();
    for (at, text) in inserts.into_iter().rev() {
        rewritten.insert_str(at, text);
    }
    Some(rewritten)
}

/// The lexer reads neither `${…}` nor `$'…\'…'` as a unit, so it can end a word in the middle of
/// one. A `${…}` with nothing to split or quote before its `}` is safe.
fn expansions_are_whole(command: &str) -> bool {
    !(command.contains("$'") && command.contains("\\'"))
        && command.split("${").skip(1).all(|rest| {
            rest.find(|ch| "} \t\n|&;()<>'\"\\`".contains(ch))
                .is_some_and(|at| rest[at..].starts_with('}'))
        })
}

/// The words between two control operators, without redirections.
struct Command<'a> {
    /// The operator before it, empty for the first.
    after: &'static str,
    words: Vec<&'a Word>,
    /// Behind its last word or redirection target.
    end: usize,
    /// Whether a redirection replaces its stdin.
    input: bool,
}

impl Command<'_> {
    fn is_empty(&self) -> bool {
        self.end == 0
    }

    fn ends_in_array_name(&self) -> bool {
        self.words
            .last()
            .is_some_and(|word| word.raw.ends_with('='))
    }
}

fn commands(tokens: &[Token]) -> Vec<Command<'_>> {
    let empty = |after| Command {
        after,
        words: Vec::new(),
        end: 0,
        input: false,
    };
    let mut commands = Vec::new();
    let mut command = empty("");
    let mut target = false;
    for token in tokens {
        match token {
            Token::Control(operator) => {
                commands.push(std::mem::replace(&mut command, empty(operator)));
                target = false;
            }
            Token::Redirect { input } => {
                command.input |= input;
                target = true;
            }
            Token::Word(word) => {
                command.end = word.end;
                if !std::mem::take(&mut target) {
                    command.words.push(word);
                }
            }
        }
    }
    commands.push(command);
    commands
}

/// A compound command or subshell.
struct Scope {
    closer: &'static str,
    parent: Option<usize>,
    /// Whether its stdin is a pipe or a redirection of its own.
    own_input: bool,
    /// Whether it is a loop in which `read` takes lines from the loop's stdin.
    reads: bool,
}

impl Scope {
    fn is_loop(&self) -> bool {
        self.closer == "done"
    }
}

/// Whether the command at `index` has the stdin that a loop around it takes lines from with
/// `read`. False for any structure that is not followed here, as a redirection would then override
/// input the command was given.
fn takes_loop_input(commands: &[Command<'_>], index: usize) -> bool {
    let Some((mut scopes, places)) = scopes(commands) else {
        return false;
    };
    for (command, place) in commands.iter().zip(&places) {
        if !reads_stdin(command) {
            continue;
        }
        let mut place = *place;
        while let Some(scope) = place.map(|at| &mut scopes[at]) {
            scope.reads |= scope.is_loop();
            place = scope.parent.filter(|_| !scope.own_input);
        }
    }
    let mut place = places[index];
    while let Some(scope) = place.map(|at| &scopes[at]) {
        if scope.reads {
            return true;
        }
        place = scope.parent.filter(|_| !scope.own_input);
    }
    false
}

fn reads_stdin(command: &Command<'_>) -> bool {
    let Some(at) = executable(&command.words) else {
        return false;
    };
    // Any later `-…u…` counts, as telling options from their values is not needed to err towards
    // no redirect.
    command.words[at].plain() == Some("read")
        && !command.words[at + 1..]
            .iter()
            .any(|word| word.value.starts_with('-') && word.value.contains('u'))
}

/// Every scope, and for each command the scope whose stdin it has; `None` for a command with input
/// of its own.
fn scopes(commands: &[Command<'_>]) -> Option<(Vec<Scope>, Vec<Option<usize>>)> {
    let mut scopes: Vec<Scope> = Vec::new();
    let mut places = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    // Stays set over a newline behind `|`, as the next command is still its reader.
    let mut piped = false;
    for (index, command) in commands.iter().enumerate() {
        let mut enter = |closer, open: &mut Vec<usize>, piped: &mut bool| {
            scopes.push(Scope {
                closer,
                parent: open.last().copied(),
                own_input: std::mem::take(piped),
                reads: false,
            });
            open.push(scopes.len() - 1);
        };
        let mut closed = Vec::new();
        match command.after {
            "|" => piped = true,
            "(" => enter(")", &mut open, &mut piped),
            ")" => {
                if commands[index - 1].is_empty()
                    && commands[index - 1].after == "("
                    && !commands[index - 2].ends_in_array_name()
                {
                    // A function's body has the stdin of its callers.
                    return None;
                }
                closed.push((open.pop()?, ")"));
            }
            _ => {}
        }
        for word in &command.words {
            match word.plain() {
                Some("while" | "until" | "for" | "select") => enter("done", &mut open, &mut piped),
                Some("if") => enter("fi", &mut open, &mut piped),
                Some("{") => enter("}", &mut open, &mut piped),
                Some("then" | "elif" | "else" | "do" | "!" | "time") => {}
                Some("done") => closed.push((open.pop()?, "done")),
                Some("fi") => closed.push((open.pop()?, "fi")),
                Some("}") => closed.push((open.pop()?, "}")),
                Some("case" | "function" | "coproc") => return None,
                _ => break,
            }
        }
        for (scope, closer) in closed {
            if scopes[scope].closer != closer {
                return None;
            }
            scopes[scope].own_input |= command.input;
        }
        let own_input = command.input || piped;
        places.push(open.last().copied().filter(|_| !own_input));
        piped &= command.is_empty();
    }
    open.is_empty().then_some((scopes, places))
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

fn is_heavy(words: &[&Word], route: &Route) -> bool {
    let name = program_name(&words[0].value);
    let args: Vec<&str> = words[1..].iter().map(|word| word.value.as_str()).collect();
    let listed = |entries: &[String]| {
        entries.iter().any(|entry| {
            let mut parts = entry.split_whitespace();
            parts
                .next()
                .is_some_and(|program| program_name(program) == name)
                && parts
                    .enumerate()
                    .all(|(index, part)| args.get(index) == Some(&part))
        })
    };
    let base = if route.heavy.is_empty() {
        builtin_heavy(name, &args)
    } else {
        listed(&route.heavy)
    };
    (base || listed(&route.extra)) && !listed(&route.skip)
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
                || (name != "npm" && matches!(script(first).as_str(), "build" | "test" | "lint"))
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
        | "ctest" | "mvn" | "mvnw" | "gradle" | "gradlew" | "rake" | "rspec" => true,
        "deno" => matches!(first, "test" | "check"),
        "dotnet" | "swift" => matches!(first, "build" | "test"),
        "zig" => first == "build",
        "mix" => matches!(first, "test" | "compile"),
        "just" | "task" => matches!(script(first).as_str(), "test" | "check" | "build"),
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
        rewrite(command, &route(&[]))
    }

    fn route(heavy: &[&str]) -> Route {
        Route {
            enabled: true,
            heavy: heavy.iter().map(|&entry| entry.to_owned()).collect(),
            extra: Vec::new(),
            skip: Vec::new(),
        }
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
    fn keeps_a_loops_list_from_the_commands_in_its_body() {
        for (command, expected) in [
            (
                "while read -r t; do cargo test \"$t\"; done < tests.txt",
                "while read -r t; do aspc run -- cargo test \"$t\" </dev/null; done < tests.txt",
            ),
            (
                "ls | while IFS= read -r t\ndo\n  make \"$t\" >log 2>&1 # all\ndone",
                "ls | while IFS= read -r t\ndo\n  aspc run -- make \"$t\" >log 2>&1 </dev/null # all\ndone",
            ),
            (
                "done=(); while :; do read -r t || break; if true; then (cd x && make) || exit; fi; done",
                "done=(); while :; do read -r t || break; if true; then (cd x && aspc run -- make </dev/null) || exit; fi; done",
            ),
            (
                "make && while read t; do { make; } 3<x; done <y; make",
                "aspc run -- make && while read t; do { aspc run -- make </dev/null; } 3<x; done <y; aspc run -- make",
            ),
            (
                "for d in a b; do make; while read t; do :; done; done <y",
                "for d in a b; do aspc run -- make </dev/null; while read t; do :; done; done <y",
            ),
            (
                "while read -r t; do make \"${t%.rs}\" ${t#tests/}; done <y",
                "while read -r t; do aspc run -- make \"${t%.rs}\" ${t#tests/} </dev/null; done <y",
            ),
            (
                "while IFS=$'\\t' read -r a b; do make \"$a\"; done <y",
                "while IFS=$'\\t' read -r a b; do aspc run -- make \"$a\" </dev/null; done <y",
            ),
        ] {
            assert_eq!(heavy(command).as_deref(), Some(expected));
        }
    }

    #[test]
    fn leaves_a_loops_command_the_input_it_was_given() {
        for body in [
            "echo x | make",
            "echo x |\n make",
            "make <x",
            "make 0<&3",
            "echo x | (cd y && make)",
            "echo x | { make; }",
            "{ make; } <x",
            "(make) <x",
            "if true; then make; fi <x",
            "echo x | while :; do make; done",
            "f() { make; }; f <x",
            "case $t in a) make;; esac",
        ] {
            let command = format!("while read -r t; do {body}; done <y");
            let expected = command.replace("make", "aspc run -- make");
            assert_eq!(heavy(&command), Some(expected));
        }
        for command in [
            "while read -r t <&3; do make; done 3<y",
            "while read -ru3 t; do make; done 3<y",
            "while true; do make; done",
            "for d in a b; do make; while read t; do :; done <y; done",
            "read -r t; make",
            "while read -t 5 -u 3 t; do make; done 3<y",
            "while read -r -d '' -u 3 f; do make; done 3<y",
            "while read -p x -u 3 t; do make; done 3<y",
        ] {
            let expected = command.replace("make", "aspc run -- make");
            assert_eq!(heavy(command), Some(expected));
        }
        // The hook's lexer ends a word inside each of these.
        for (command, program) in [
            (
                "while read -r l; do cargo test ${l%%|*}; done < list",
                "cargo",
            ),
            (
                "while read -r l; do make \"${l:-\"a|b\"}\"; done < list",
                "make",
            ),
            (
                "while read -r t; do pytest tests/(unit|e2e)/$t; done < list",
                "pytest",
            ),
            (
                "while read -r t; do make $'a\\'|b' \\'; done < list",
                "make",
            ),
        ] {
            let expected = command.replace(program, &format!("aspc run -- {program}"));
            assert_eq!(heavy(command), Some(expected));
        }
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
        let configured = route(&["just test", "cargo"]);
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
            if let Some(output) = decide(&input, &|_| None, &route(&[])) {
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
                    Just("while"), Just("read"), Just("do"), Just("done"), Just("<"), Just("{"),
                    Just("}"),
                ],
                0..12,
            )
        ) {
            let command = parts.join(" ");
            let _ = rewrite(&command, &route(&[]));
        }
    }
}
