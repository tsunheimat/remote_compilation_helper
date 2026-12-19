//! Bounded, pure-Rust semantic shell AST and verification planner.
//!
//! Discovers executable-word insertion spans in-process with zero external
//! interpreters, subprocesses, or timeouts. Authored shell bytes, quoting,
//! expansion, cwd changes, operators, and redirects remain in the invoking
//! shell. Unsupported grammar is an optimization miss (`Ok(None)`), never
//! permission to execute or a fail-closed runtime error.

use anyhow::{Result, ensure};
use serde::Deserialize;

const MAX_COMMAND_BYTES: usize = 65_536;
const MAX_TOKENS: usize = 4096;
const MAX_DEPTH: usize = 24;

const CANDIDATE_WORDS: &[&str] = &[
    "rtk",
    "go",
    "cargo",
    "swift",
    "pytest",
    "uv",
    "npm",
    "pnpm",
    "bun",
    "bunx",
    "node",
    "make",
    "npx",
    "vitest",
    "jest",
    "tsc",
    "eslint",
    "prettier",
    "playwright",
    "vite",
    "run_tests.sh",
];

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_bounded_keyword(haystack: &str, needle: &str, check_right_boundary: bool) -> bool {
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    if nlen == 0 || bytes.len() < nlen {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let idx = offset + rel;
        let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let end = idx + nlen;
        let right_ok = !check_right_boundary || end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = idx + 1;
    }
    false
}

/// Fast, zero-allocation token-boundary prefilter. Rejects incidental substrings
/// inside prose/arguments (such as `good`, `ago`, `ubuntu`, `move`) while matching
/// bare, path-qualified, or quoted tool invocations (`go`, `/bin/go`, `'go'`).
pub(super) fn is_candidate(command: &str) -> bool {
    command.len() <= MAX_COMMAND_BYTES
        && (CANDIDATE_WORDS
            .iter()
            .any(|word| contains_bounded_keyword(command, word, true))
            || contains_bounded_keyword(command, "python", false))
}

/// Fast lexical structure check for compound/redirected commands that may
/// contain either shared-workspace verification or native compilation stages.
pub(super) fn needs_structure(command: &str) -> bool {
    command.len() <= MAX_COMMAND_BYTES
        && command.bytes().any(|byte| b";&|()<>\n\r".contains(&byte))
        && (is_candidate(command)
            || [
                "rustc", "gcc", "g++", "clang", "clang++", "cc", "c++", "cmake", "ninja", "meson",
                "nix",
            ]
            .iter()
            .any(|word| contains_bounded_keyword(command, word, true)))
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HookPlan {
    pub(crate) version: u8,
    pub(crate) insertions: Vec<HookInsertion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HookInsertion {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) command_end: usize,
    pub(crate) word: String,
    pub(crate) argv: Vec<ArgumentSpan>,
    pub(crate) env: Vec<String>,
    pub(crate) verification: bool,
    pub(crate) native_eligible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArgumentSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    version: u8,
    insertions: Vec<Insertion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Insertion {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) word: String,
    pub(crate) env: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    value: String,
    raw: String,
    start: usize,
    end: usize,
    operator: bool,
}

#[derive(Debug, Clone, Copy)]
struct ParseMiss;

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn is_assignment(raw: &str) -> bool {
    let Some((lhs, _)) = raw.split_once('=') else {
        return false;
    };
    let name = lhs.strip_suffix('+').unwrap_or(lhs);
    valid_env_name(name)
}

fn is_script_name(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "typecheck",
        "verify",
        "build",
        "check",
        "test",
        "lint",
        "vet",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = name.strip_prefix(prefix) {
            return (rest.is_empty() || rest.starts_with([':', '.', '-'])) && !rest.contains('\n');
        }
    }
    false
}

fn is_python_exe(exe: &str) -> bool {
    if exe == "python" || exe == "python3" {
        return true;
    }
    exe.strip_prefix("python3.")
        .is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()))
}

fn is_timeout_duration(value: &str) -> bool {
    let core = value.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(value);
    if core.is_empty() {
        return false;
    }
    match core.split_once('.') {
        Some((whole, frac)) => {
            !whole.is_empty()
                && !frac.is_empty()
                && whole.bytes().all(|b| b.is_ascii_digit())
                && frac.bytes().all(|b| b.is_ascii_digit())
        }
        None => core.bytes().all(|b| b.is_ascii_digit()),
    }
}

fn is_separator(op: &str) -> bool {
    matches!(op, ";" | "&&" | "||" | "|" | "|&" | "&" | "(" | ")")
}

fn is_redirect(op: &str) -> bool {
    matches!(
        op,
        ">" | ">>" | "<" | "<<<" | "<>" | ">&" | "<&" | ">|" | "&>" | "&>>"
    )
}

fn is_stateful_builtin(word: &str) -> bool {
    matches!(
        word,
        "export" | "unset" | "declare" | "typeset" | "local" | "readonly" | "set" | "builtin"
    )
}

fn is_control_or_forbidden(word: &str) -> bool {
    matches!(
        word,
        "if" | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "select"
            | "function"
            | "{"
            | "}"
            | "[["
            | "]]"
            | "coproc"
            | "alias"
            | "unalias"
            | "source"
            | "."
            | "eval"
            | "hash"
            | "enable"
            | "disable"
    ) || (word != "export" && is_stateful_builtin(word))
}

fn is_shell_whitespace(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\x1c'..='\x1f')
}

fn next_char(source: &str, index: usize) -> char {
    source[index..]
        .chars()
        .next()
        .expect("lexer cursor must sit on a valid UTF-8 boundary")
}

fn char_len_at(source: &str, index: usize) -> usize {
    next_char(source, index).len_utf8()
}

fn posix_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Skip an opaque command or parameter substitution without interpreting its contents.
fn expansion_end(source: &str, start: usize, depth: usize) -> Result<usize, ParseMiss> {
    if depth > MAX_DEPTH {
        return Err(ParseMiss);
    }
    let bytes = source.as_bytes();
    if bytes[start] == b'`' {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                if i + 1 >= bytes.len() {
                    return Err(ParseMiss);
                }
                i += 1 + char_len_at(source, i + 1);
            } else if bytes[i] == b'`' {
                return Ok(i + 1);
            } else {
                i += char_len_at(source, i);
            }
        }
        return Err(ParseMiss);
    }
    let opening = bytes[start + 1];
    let closing = if opening == b'(' { b')' } else { b'}' };
    let mut nesting = 1usize;
    let mut quote: Option<u8> = None;
    let mut i = start + 2;
    while i < bytes.len() {
        let b = bytes[i];
        if quote == Some(b'\'') {
            if b == b'\'' {
                quote = None;
            }
            i += char_len_at(source, i);
            continue;
        }
        if b == b'\\' {
            if i + 1 >= bytes.len() {
                return Err(ParseMiss);
            }
            i += 1 + char_len_at(source, i + 1);
            continue;
        }
        if b == b'`' || source[i..].starts_with("$(") || source[i..].starts_with("${") {
            i = expansion_end(source, i, depth + 1)?;
            continue;
        }
        if quote == Some(b'"') {
            if b == b'"' {
                quote = None;
            }
        } else if b == b'\'' || b == b'"' {
            quote = Some(b);
        } else if b == opening {
            nesting += 1;
        } else if b == closing {
            nesting -= 1;
            if nesting == 0 {
                return Ok(i + 1);
            }
        }
        i += char_len_at(source, i);
    }
    Err(ParseMiss)
}

/// POSIX single-token lexical unquoting (matching `shlex.split(raw, comments=False, posix=True)`).
/// Opaque substitutions containing unquoted whitespace split into >1 word and keep `raw`.
fn decode(raw: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::with_capacity(raw.len());
    let mut has_token = false;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                if has_token {
                    words.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            '\'' => {
                has_token = true;
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(inner);
                }
                if !closed {
                    return raw.to_owned();
                }
            }
            '"' => {
                has_token = true;
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        closed = true;
                        break;
                    }
                    if inner == '\\' {
                        let Some(escaped) = chars.next() else {
                            return raw.to_owned();
                        };
                        if escaped == '"' || escaped == '\\' {
                            current.push(escaped);
                        } else {
                            current.push('\\');
                            current.push(escaped);
                        }
                    } else {
                        current.push(inner);
                    }
                }
                if !closed {
                    return raw.to_owned();
                }
            }
            '\\' => {
                let Some(escaped) = chars.next() else {
                    return raw.to_owned();
                };
                has_token = true;
                current.push(escaped);
            }
            other => {
                has_token = true;
                current.push(other);
            }
        }
    }
    if has_token {
        words.push(current);
    }
    if words.len() == 1 {
        words.pop().unwrap_or_else(|| raw.to_owned())
    } else {
        raw.to_owned()
    }
}

fn lex(source: &str) -> Result<Vec<Word>, ParseMiss> {
    const OPERATORS: &[&str] = &[
        "&>>", "<<<", "&&", "||", "|&", ">>", "<<", ">&", "<&", "<>", ">|", "&>",
    ];
    let mut result = Vec::new();
    let mut i = 0usize;
    while i < source.len() {
        if result.len() >= MAX_TOKENS {
            return Err(ParseMiss);
        }
        let c = next_char(source, i);
        if matches!(c, ' ' | '\t' | '\r') {
            i += 1;
            continue;
        }
        if matches!(c, '\n' | '#') {
            return Err(ParseMiss);
        }
        if source[i..].starts_with("<(") || source[i..].starts_with(">(") {
            return Err(ParseMiss);
        }
        let start = i;
        if matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') {
            let op = OPERATORS
                .iter()
                .copied()
                .find(|candidate| source[i..].starts_with(candidate))
                .unwrap_or(&source[i..i + 1]);
            if op == "<<" {
                return Err(ParseMiss);
            }
            i += op.len();
            result.push(Word {
                value: op.to_owned(),
                raw: op.to_owned(),
                start,
                end: i,
                operator: true,
            });
            continue;
        }
        let mut quote: Option<char> = None;
        while i < source.len() {
            let ch = next_char(source, i);
            if quote == Some('\'') {
                i += ch.len_utf8();
                if ch == '\'' {
                    quote = None;
                }
                continue;
            }
            if ch == '\\' {
                if i + 1 >= source.len() {
                    return Err(ParseMiss);
                }
                i += 1 + char_len_at(source, i + 1);
                continue;
            }
            if ch == '`' || source[i..].starts_with("$(") || source[i..].starts_with("${") {
                i = expansion_end(source, i, 0)?;
                continue;
            }
            if quote == Some('"') {
                if ch == '"' {
                    quote = None;
                }
                i += ch.len_utf8();
                continue;
            }
            if source[i..].starts_with("<(") || source[i..].starts_with(">(") {
                return Err(ParseMiss);
            }
            if is_shell_whitespace(ch) || matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')') {
                break;
            }
            if ch == '\'' || ch == '"' {
                quote = Some(ch);
            }
            i += ch.len_utf8();
        }
        if quote.is_some() {
            return Err(ParseMiss);
        }
        let raw = &source[start..i];
        if raw.is_empty() {
            return Err(ParseMiss);
        }
        result.push(Word {
            value: decode(raw),
            raw: raw.to_owned(),
            start,
            end: i,
            operator: false,
        });
    }
    Ok(result)
}

/// Validate sequence/pipeline/group structure and retain word spans.
fn invocations(tokens: &[Word]) -> Result<Vec<Vec<Word>>, ParseMiss> {
    let mut result = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0usize;
    let mut expect_command = true;
    let mut previous: Option<&str> = None;
    for token in tokens {
        if token.operator && is_separator(&token.value) {
            if !current.is_empty() {
                result.push(std::mem::take(&mut current));
                expect_command = false;
            }
            let op = token.value.as_str();
            if op == "(" {
                if !expect_command {
                    return Err(ParseMiss);
                }
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(ParseMiss);
                }
            } else if op == ")" {
                if depth == 0 || (expect_command && !matches!(previous, Some(";" | "&"))) {
                    return Err(ParseMiss);
                }
                depth -= 1;
                expect_command = false;
            } else {
                if expect_command {
                    return Err(ParseMiss);
                }
                expect_command = true;
            }
            previous = Some(op);
        } else {
            if !expect_command && current.is_empty() {
                return Err(ParseMiss);
            }
            current.push(token.clone());
            previous = None;
        }
    }
    if !current.is_empty() {
        result.push(current);
        expect_command = false;
    }
    if depth != 0 || (expect_command && !matches!(previous, Some(";" | "&") | None)) {
        return Err(ParseMiss);
    }
    Ok(result)
}

fn is_dynamic_fd_binding(raw: &str) -> bool {
    raw.strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
        .is_some_and(valid_env_name)
}

/// Ignore redirections for classification without moving a single byte.
fn arguments(tokens: &[Word]) -> Result<Vec<Word>, ParseMiss> {
    let mut kept: Vec<Word> = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let token = &tokens[i];
        if token.operator {
            if !is_redirect(&token.value) || i + 1 == tokens.len() || tokens[i + 1].operator {
                return Err(ParseMiss);
            }
            if let Some(last) = kept.last()
                && last.end == token.start
            {
                if !last.raw.is_empty() && last.raw.bytes().all(|b| b.is_ascii_digit()) {
                    kept.pop();
                } else if is_dynamic_fd_binding(&last.raw) {
                    return Err(ParseMiss);
                }
            }
            i += 2;
        } else {
            kept.push(token.clone());
            i += 1;
        }
    }
    Ok(kept)
}

fn literal(word: &Word) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = word.raw.chars();
    while let Some(c) = chars.next() {
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            }
        } else if c == '\\' {
            let Some(escaped) = chars.next() else {
                return false;
            };
            if matches!(
                escaped,
                '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '~' | '\n'
            ) {
                return false;
            }
        } else if quote == Some('"') {
            if c == '"' {
                quote = None;
            } else if matches!(c, '$' | '`') {
                return false;
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if matches!(c, '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '~') {
            return false;
        }
    }
    quote.is_none()
}

/// A single, literal workload. Wrapper names are never policy identities.
/// Keep the original argv and shell source; only a selected executable may be
/// replaced with its verified lexical path at the transport boundary.
#[derive(Debug, Clone)]
pub(crate) struct Workload {
    pub(crate) policy_base: String,
    pub(crate) executable: String,
    pub(crate) selected_runtime: bool,
    pub(crate) is_test: bool,
    location: WorkloadLocation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkloadLocation {
    Argument(usize),
    Source {
        argument: usize,
        start: usize,
        end: usize,
    },
}

impl Workload {
    pub(crate) fn bind(
        &self,
        command: &rch_common::invocation::CommandSpec,
        executable: &str,
    ) -> anyhow::Result<rch_common::invocation::CommandSpec> {
        use rch_common::invocation::CommandSpec;
        anyhow::ensure!(
            prove_workload(command)?.is_some_and(|proof| proof.executable == self.executable
                && proof.policy_base == self.policy_base
                && proof.location == self.location),
            "workload changed before executable binding"
        );
        fn replace(args: &mut [String], path: &WorkloadLocation, value: &str) {
            match path {
                WorkloadLocation::Argument(index) => args[*index] = value.into(),
                WorkloadLocation::Source {
                    argument,
                    start,
                    end,
                } => {
                    let source = &mut args[*argument];
                    source.replace_range(*start..*end, &shell_words::quote(value));
                }
            }
        }
        let mut result = command.clone();
        match &mut result {
            CommandSpec::Argv(args) => replace(args, &self.location, executable),
            CommandSpec::Shell(source) => {
                replace(std::slice::from_mut(source), &self.location, executable)
            }
        }
        Ok(result)
    }
}

/// This is admission proof, unlike the rewrite planner's search for stages.
/// A shell containing even one extra command, redirect, expansion or control
/// operator cannot borrow the authority of a recognized test somewhere in it.
pub(crate) fn prove_workload(
    command: &rch_common::invocation::CommandSpec,
) -> anyhow::Result<Option<Workload>> {
    use rch_common::invocation::CommandSpec;
    fn source(source: &str, depth: usize) -> anyhow::Result<Option<Workload>> {
        let words = lex(source).map_err(|_| anyhow::anyhow!("unproven workload shell syntax"))?;
        anyhow::ensure!(
            !words.is_empty() && words.iter().all(|word| !word.operator && literal(word)),
            "unproven workload shell: requires one literal command without expansions or operators"
        );
        let mut offset = 0;
        if words[0].value == "exec" {
            offset = 1;
            if words.get(offset).is_some_and(|word| word.value == "--") {
                offset += 1;
            }
        }
        anyhow::ensure!(
            words
                .get(offset)
                .is_some_and(|word| !is_assignment(&word.raw)
                    && !word.value.starts_with('-')
                    && !is_control_or_forbidden(&word.value)
                    && !is_stateful_builtin(&word.value)
                    && !matches!(word.value.as_str(), "exec" | "command")),
            "unproven workload shell prefix"
        );
        let args = words[offset..]
            .iter()
            .map(|word| word.value.clone())
            .collect::<Vec<_>>();
        let Some(mut proof) = argv(&args, depth + 1)? else {
            return Ok(None);
        };
        match proof.location {
            WorkloadLocation::Argument(index) => {
                let word = &words[offset + index];
                proof.location = WorkloadLocation::Source {
                    argument: 0,
                    start: word.start,
                    end: word.end,
                };
            }
            WorkloadLocation::Source { .. } => {
                anyhow::bail!("nested workload shells are unsupported")
            }
        }
        Ok(Some(proof))
    }
    fn argv(args: &[String], depth: usize) -> anyhow::Result<Option<Workload>> {
        anyhow::ensure!(
            depth <= MAX_DEPTH && !args.is_empty(),
            "unproven workload wrapper depth or empty argv"
        );
        let base = posix_basename(&args[0]);
        if args
            .get(1)
            .is_some_and(|arg| matches!(arg.as_str(), "--version" | "-V" | "--help" | "-h"))
        {
            return Ok(None);
        }
        if base == "rtk" {
            let mut offset = 1;
            while args.get(offset).is_some_and(|arg| {
                matches!(
                    arg.as_str(),
                    "-v" | "-vv" | "-vvv" | "--verbose" | "--ultra-compact"
                )
            }) {
                offset += 1;
            }
            anyhow::ensure!(
                args.get(offset).is_none_or(|arg| arg != "run"),
                "unproven RTK run source; use proxy with literal argv"
            );
            if args
                .get(offset)
                .is_some_and(|arg| matches!(arg.as_str(), "proxy" | "test" | "err" | "summary"))
            {
                offset += 1;
                if args.get(offset).is_some_and(|arg| arg == "--") {
                    offset += 1;
                }
            }
            if args.get(offset).is_none_or(|arg| arg.starts_with('-')) {
                return Ok(None);
            }
            let Some(mut proof) = argv(&args[offset..], depth + 1)? else {
                return Ok(None);
            };
            match &mut proof.location {
                WorkloadLocation::Argument(index) => *index += offset,
                WorkloadLocation::Source { argument, .. } => *argument += offset,
            }
            return Ok(Some(proof));
        }
        if matches!(base, "sh" | "bash") {
            anyhow::ensure!(
                args.len() == 3 && args[1] == "-c",
                "unproven workload shell: only -c with one literal source is supported"
            );
            let Some(mut proof) = source(&args[2], depth + 1)? else {
                return Ok(None);
            };
            let WorkloadLocation::Source { argument, .. } = &mut proof.location else {
                unreachable!()
            };
            *argument = 2;
            return Ok(Some(proof));
        }
        // All argv bytes are already literal data. Never reparse a caller's
        // argument as shell source or search its text for a workload name.
        let joined = shell_words::join(args.iter().map(String::as_str));
        let words = lex(&joined).map_err(|_| anyhow::anyhow!("invalid workload argv"))?;
        let mut runtime_kind = None;
        if !family_with_runtime(&words, depth, &mut runtime_kind)
            && !rch_common::classify_command(&joined).is_compilation
        {
            if matches!(runtime_kind, Some(TestRuntime::Module)) {
                let leading = args[1..]
                    .iter()
                    .take_while(|arg| arg.starts_with('-') && !matches!(arg.as_str(), "-c" | "--"));
                let module = leading
                    .enumerate()
                    .find(|(_, arg)| arg.as_str() == "-m")
                    .and_then(|(index, _)| args.get(index + 2));
                anyhow::ensure!(
                    !module.is_some_and(|module| matches!(module.as_str(), "pytest" | "unittest")),
                    "unrecognized test runtime options; required route cannot be proven"
                );
            }
            return Ok(None);
        }
        if depth > 0 && base == "go" {
            let values = args[1..].iter().map(String::as_str).collect::<Vec<_>>();
            anyhow::ensure!(
                rch_common::patterns::go_subcommand_index(&values) == Some(0),
                "wrapped go -C requires a separately selected cwd"
            );
        }
        anyhow::ensure!(
            !matches!(base, "env" | "nice" | "timeout" | "uv" | "exec" | "command"),
            "unproven workload wrapper"
        );
        let module = matches!(runtime_kind, Some(TestRuntime::Module))
            .then(|| selected_test_module(&args[1..]))
            .flatten();
        Ok(Some(Workload {
            policy_base: module.unwrap_or(base).into(),
            executable: args[0].clone(),
            selected_runtime: runtime_kind.is_some(),
            is_test: runtime_kind.is_some() || test_leaf(args),
            location: WorkloadLocation::Argument(0),
        }))
    }
    let length = match command {
        CommandSpec::Argv(args) => shell_words::join(args.iter().map(String::as_str)),
        CommandSpec::Shell(source) => source.clone(),
    };
    anyhow::ensure!(
        length.len() <= MAX_COMMAND_BYTES && !length.contains('\0'),
        "workload exceeds the literal command bound"
    );
    match command {
        CommandSpec::Argv(args) => argv(args, 0),
        CommandSpec::Shell(text) => source(text, 0),
    }
}

/// Placement only, after workload proof. Never searches argument substrings
/// for authority, and keeps ordinary builds/lints on their existing contracts.
fn test_leaf(args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    if rch_common::classify_command(&shell_words::join(args))
        .kind
        .is_some_and(|kind| kind.is_test_command())
    {
        return true;
    }
    let base = posix_basename(&args[0]);
    let values = &args[1..];
    match base {
        "vitest" | "jest" => true,
        "swift" | "playwright" => values.first().is_some_and(|value| value == "test"),
        "npm" | "pnpm" | "bun" => {
            let mut index = 0;
            while let Some(value) = values.get(index) {
                if matches!(
                    value.as_str(),
                    "--prefix" | "--dir" | "-C" | "--filter" | "--cwd" | "--workspace" | "-w"
                ) {
                    index += 2;
                } else if value.starts_with("--prefix=")
                    || value.starts_with("--dir=")
                    || value.starts_with("--filter=")
                    || value.starts_with("--cwd=")
                    || value.starts_with("--workspace=")
                    || matches!(value.as_str(), "-r" | "--recursive" | "--workspaces")
                {
                    index += 1;
                } else {
                    break;
                }
            }
            if values
                .get(index)
                .is_some_and(|value| matches!(value.as_str(), "exec" | "x"))
            {
                return test_leaf(&values[index + 1..]);
            }
            if values
                .get(index)
                .is_some_and(|value| matches!(value.as_str(), "run" | "run-script"))
            {
                index += 1;
            }
            values.get(index).is_some_and(|name| test_script_name(name))
        }
        "npx" | "bunx" => {
            let mut index = 0;
            while let Some(value) = values.get(index) {
                if matches!(value.as_str(), "-p" | "--package") {
                    index += 2;
                } else if value.starts_with("--package=")
                    || matches!(value.as_str(), "--" | "--no-install" | "--yes" | "-y")
                {
                    index += 1;
                } else {
                    break;
                }
            }
            index < values.len() && test_leaf(&values[index..])
        }
        "make" => {
            let mut index = 0;
            while let Some(value) = values.get(index) {
                if matches!(
                    value.as_str(),
                    "-C" | "--directory" | "-f" | "--file" | "-j" | "--jobs"
                ) {
                    index += 2;
                    continue;
                }
                if test_script_name(value) {
                    return true;
                }
                index += 1;
            }
            false
        }
        _ => matches!(
            args[0].as_str(),
            "scripts/run_tests.sh" | "./scripts/run_tests.sh"
        ),
    }
}

fn test_script_name(name: &str) -> bool {
    name.strip_prefix("test")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '.', '-']))
}

fn selected_test_module<T: AsRef<str>>(args: &[T]) -> Option<&str> {
    let mut index = 0;
    loop {
        match args.get(index)?.as_ref() {
            "-I" | "-B" | "-E" | "-s" | "-S" | "-u" => index += 1,
            "-W" | "-X" => {
                args.get(index + 1)?;
                index += 2;
            }
            option if option.starts_with("-W") || option.starts_with("-X") => index += 1,
            "-m" => {
                return args
                    .get(index + 1)
                    .map(AsRef::as_ref)
                    .filter(|module| matches!(*module, "pytest" | "unittest"));
            }
            // A script, -c, --, or informational option owns the remaining
            // argv. Later -m words are data, including pytest marker options.
            _ => return None,
        }
    }
}

fn family(words: &[Word], depth: usize) -> bool {
    family_with_runtime(words, depth, &mut None)
}

enum TestRuntime {
    EntryPoint,
    Module,
}

fn family_with_runtime(
    words: &[Word],
    depth: usize,
    selected_runtime: &mut Option<TestRuntime>,
) -> bool {
    if words.is_empty() || depth > MAX_DEPTH || !literal(&words[0]) {
        return false;
    }
    let exe = posix_basename(&words[0].value);
    let mut args = &words[1..];
    if exe == "rch" {
        return false;
    }
    if exe == "rtk" {
        while !args.is_empty()
            && matches!(
                args[0].value.as_str(),
                "-v" | "-vv" | "-vvv" | "--verbose" | "--ultra-compact" | "--skip-env"
            )
        {
            args = &args[1..];
        }
        if args.is_empty() || !literal(&args[0]) {
            return false;
        }
        let mode = args[0].value.as_str();
        let mut payload = &args[1..];
        while !payload.is_empty()
            && matches!(payload[0].value.as_str(), "--ultra-compact" | "--skip-env")
        {
            payload = &payload[1..];
        }
        if !payload.is_empty() && payload[0].value == "--" {
            payload = &payload[1..];
        }
        if mode == "run" {
            if payload.is_empty() || !payload.iter().all(literal) {
                return false;
            }
            if matches!(payload[0].value.as_str(), "-c" | "--command") {
                return payload.len() == 2
                    && !plan_insertions(&payload[1].value, depth + 1, true).is_empty();
            }
            if let Some(cmd) = payload[0].value.strip_prefix("--command=") {
                return payload.len() == 1 && !plan_insertions(cmd, depth + 1, true).is_empty();
            }
            let joined = payload
                .iter()
                .map(|w| w.value.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            return !plan_insertions(&joined, depth + 1, true).is_empty();
        }
        if matches!(mode, "proxy" | "test" | "err" | "summary") {
            return family(payload, depth + 1);
        }
        return family(args, depth + 1);
    }

    let values: Vec<&str> = args
        .iter()
        .map(|w| if literal(w) { w.value.as_str() } else { "" })
        .collect();

    if matches!(exe, "bash" | "sh") {
        if args.len() < 2 || !matches!(values[0], "-c" | "-lc") || !literal(&args[1]) {
            return false;
        }
        return !plan_insertions(&args[1].value, depth + 1, true).is_empty();
    }
    if matches!(exe, "command" | "exec") {
        return false;
    }
    if matches!(exe, "env" | "nice" | "timeout") {
        let mut i = 0usize;
        while i < args.len() {
            let value = values[i];
            if exe == "env" && is_assignment(&args[i].value) {
                i += 1;
                continue;
            }
            if value.is_empty() {
                return false;
            }
            if value == "--" {
                i += 1;
                break;
            }
            if exe == "env" && matches!(value, "-i" | "--ignore-environment") {
                i += 1;
            } else if (exe == "env" && matches!(value, "-C" | "--chdir" | "-u" | "--unset"))
                || (exe == "nice" && matches!(value, "-n" | "--adjustment"))
                || (exe == "timeout" && matches!(value, "-s" | "--signal" | "-k" | "--kill-after"))
            {
                i += 2;
            } else if (exe == "env"
                && (value.starts_with("--chdir=") || value.starts_with("--unset=")))
                || (matches!(exe, "nice" | "timeout") && value.starts_with('-'))
            {
                i += 1;
            } else {
                break;
            }
        }
        if exe == "timeout" {
            if i >= args.len() || !is_timeout_duration(values[i]) {
                return false;
            }
            i += 1;
        }
        return i < args.len() && family(&args[i..], depth + 1);
    }
    if matches!(exe, "go" | "cargo" | "swift") {
        let mut sub_values = &values[..];
        if exe == "cargo" && sub_values.first().is_some_and(|v| v.starts_with('+')) {
            sub_values = &sub_values[1..];
        }
        if exe == "go" {
            let Some(index) = rch_common::patterns::go_subcommand_index(sub_values) else {
                return false;
            };
            sub_values = &sub_values[index..];
        }
        let Some(&sub) = sub_values.first() else {
            return false;
        };
        return match exe {
            "go" => matches!(sub, "test" | "vet" | "build"),
            "cargo" => matches!(sub, "test" | "t" | "check" | "c" | "build" | "b" | "clippy"),
            "swift" => matches!(sub, "test" | "build"),
            _ => false,
        };
    }
    if exe == "pytest" {
        *selected_runtime = Some(TestRuntime::EntryPoint);
        return true;
    }
    if is_python_exe(exe) {
        *selected_runtime = Some(TestRuntime::Module);
        return selected_test_module(&values).is_some();
    }
    if exe == "uv" {
        if values.first().copied() != Some("run") {
            return false;
        }
        let mut i = 1usize;
        while i < values.len() && values[i].starts_with('-') {
            i += if matches!(
                values[i],
                "--project" | "--directory" | "--package" | "--python" | "--with" | "--group"
            ) {
                2
            } else {
                1
            };
        }
        return i < args.len() && family(&args[i..], depth + 1);
    }
    if exe == "node" {
        const TAKING_VALUE: &[&str] = &[
            "--require",
            "-r",
            "--import",
            "--loader",
            "--experimental-loader",
            "--test-name-pattern",
            "--test-skip-pattern",
            "--test-concurrency",
            "--test-timeout",
            "--test-shard",
            "--test-reporter",
        ];
        const STANDALONE: &[&str] = &[
            "--test-only",
            "--test-force-exit",
            "--no-warnings",
            "--trace-warnings",
            "--enable-source-maps",
        ];
        let mut i = 0usize;
        while i < args.len() {
            if !literal(&args[i]) {
                return false;
            }
            let option = args[i].value.as_str();
            let (flag, has_eq, inline_val) = match option.split_once('=') {
                Some((f, v)) => (f, true, v),
                None => (option, false, ""),
            };
            if flag == "--test" {
                return !has_eq || !inline_val.is_empty();
            }
            if TAKING_VALUE.contains(&flag) {
                let val = if has_eq {
                    inline_val
                } else {
                    i += 1;
                    if i >= args.len() || !literal(&args[i]) {
                        return false;
                    }
                    args[i].value.as_str()
                };
                if val.is_empty()
                    || (flag == "--test-reporter"
                        && !matches!(val, "spec" | "tap" | "dot" | "junit" | "lcov"))
                {
                    return false;
                }
            } else if STANDALONE.contains(&option)
                || (option.starts_with("-r") && !option.starts_with("--") && option.len() > 2)
            {
                // Valid standalone option or `-rmodule` short require.
            } else {
                return false;
            }
            i += 1;
        }
        return false;
    }
    if matches!(exe, "npm" | "pnpm" | "bun") {
        let mut i = 0usize;
        while i < values.len() {
            let value = values[i];
            if matches!(
                value,
                "--prefix" | "--dir" | "-C" | "--filter" | "--cwd" | "--workspace" | "-w"
            ) {
                i += 2;
            } else if value.starts_with("--prefix=")
                || value.starts_with("--dir=")
                || value.starts_with("--filter=")
                || value.starts_with("--cwd=")
                || value.starts_with("--workspace=")
                || matches!(value, "-r" | "--recursive" | "--workspaces")
            {
                i += 1;
            } else {
                break;
            }
        }
        if i >= values.len() {
            return false;
        }
        let rest = &values[i..];
        if rest[0] == "test" || (matches!(exe, "pnpm" | "bun") && is_script_name(rest[0])) {
            return true;
        }
        if matches!(rest[0], "run" | "run-script") && rest.len() > 1 {
            return is_script_name(rest[1]);
        }
        if matches!(rest[0], "exec" | "x") {
            return i + 1 < args.len() && javascript(&args[i + 1..], depth + 1, false);
        }
        return false;
    }
    if exe == "make" {
        let mut targets = Vec::new();
        let mut i = 0usize;
        while i < values.len() {
            let v = values[i];
            if matches!(v, "-C" | "--directory" | "-f" | "--file" | "-j" | "--jobs") {
                i += 2;
                continue;
            }
            if v.is_empty() {
                return false;
            }
            if !v.starts_with('-') && !v.contains('=') {
                targets.push(v);
            }
            i += 1;
        }
        return !targets.is_empty() && targets.into_iter().all(is_script_name);
    }
    if matches!(
        words[0].value.as_str(),
        "scripts/run_tests.sh" | "./scripts/run_tests.sh"
    ) {
        return true;
    }
    javascript(words, depth + 1, true)
}

fn javascript(words: &[Word], depth: usize, direct: bool) -> bool {
    if words.is_empty() || depth > MAX_DEPTH {
        return false;
    }
    let mut i = 0usize;
    if !direct {
        while i < words.len() {
            let value = words[i].value.as_str();
            if matches!(value, "-p" | "--package") {
                i += 2;
            } else if value.starts_with("--package=")
                || matches!(value, "--" | "--no-install" | "--yes" | "-y")
            {
                i += 1;
            } else {
                break;
            }
        }
    }
    if i >= words.len() || !literal(&words[i]) {
        return false;
    }
    let exe = posix_basename(&words[i].value);
    let args: Vec<&str> = words[i + 1..]
        .iter()
        .map(|w| if literal(w) { w.value.as_str() } else { "" })
        .collect();
    if matches!(exe, "npx" | "bunx") {
        return javascript(&words[i + 1..], depth + 1, false);
    }
    if matches!(exe, "vitest" | "jest" | "tsc" | "eslint") {
        return true;
    }
    if exe == "prettier" {
        return args.contains(&"--check") || args.contains(&"-c");
    }
    !args.is_empty()
        && ((exe == "playwright" && args[0] == "test") || (exe == "vite" && args[0] == "build"))
}

pub(crate) fn plan_insertions(source: &str, depth: usize, whole_shell: bool) -> Vec<Insertion> {
    if depth > MAX_DEPTH || source.contains('\0') || source.len() > MAX_COMMAND_BYTES {
        return Vec::new();
    }
    let Ok(tokens) = lex(source) else {
        return Vec::new();
    };
    let Ok(invocs) = invocations(&tokens) else {
        return Vec::new();
    };
    let mut commands = Vec::with_capacity(invocs.len());
    for parts in &invocs {
        let Ok(args) = arguments(parts) else {
            return Vec::new();
        };
        commands.push(args);
    }

    for words in &commands {
        let mut prefix = 0usize;
        while prefix < words.len() {
            let word = &words[prefix];
            if is_assignment(&word.raw) || word.value == "!" {
                prefix += 1;
            } else if matches!(word.value.as_str(), "command" | "exec") {
                prefix += 1;
                while prefix < words.len() && words[prefix].value.starts_with('-') {
                    let option = words[prefix].value.as_str();
                    prefix += 1;
                    if option == "--" {
                        break;
                    }
                    if option == "-a" && word.value == "exec" {
                        prefix += 1;
                    }
                }
            } else {
                break;
            }
        }
        if prefix > 0 && prefix < words.len() && is_stateful_builtin(&words[prefix].value) {
            return Vec::new();
        }
    }

    let has_exports = commands
        .iter()
        .any(|words| words.first().is_some_and(|w| w.value == "export"));
    if has_exports
        && tokens.iter().any(|token| {
            token.operator
                && is_separator(&token.value)
                && !if whole_shell {
                    matches!(token.value.as_str(), ";" | "&&" | "||")
                } else {
                    token.value == ";"
                }
        })
    {
        return Vec::new();
    }

    for words in &commands {
        if words
            .first()
            .is_some_and(|w| is_control_or_forbidden(&w.value))
        {
            return Vec::new();
        }
    }

    let mut edits = Vec::new();
    let mut exported: Vec<String> = Vec::new();
    for words in &commands {
        if words.first().is_some_and(|w| w.value == "export") {
            if words.len() == 1 {
                continue;
            }
            for word in &words[1..] {
                let name = match word.raw.split_once('=') {
                    Some((lhs, _)) => lhs.strip_suffix('+').unwrap_or(lhs),
                    None => word.raw.as_str(),
                };
                if !valid_env_name(name) {
                    return Vec::new();
                }
                if !word.raw.contains('=') && !literal(word) {
                    return Vec::new();
                }
                if !exported.iter().any(|existing| existing == name) {
                    exported.push(name.to_owned());
                }
            }
            continue;
        }
        let mut i = 0usize;
        let mut env = exported.clone();
        while i < words.len() && is_assignment(&words[i].raw) {
            let lhs = words[i]
                .raw
                .split_once('=')
                .map_or(words[i].raw.as_str(), |(k, _)| k);
            env.push(lhs.strip_suffix('+').unwrap_or(lhs).to_owned());
            i += 1;
        }
        if i < words.len() && words[i].value == "!" && words[i].raw == "!" {
            i += 1;
        }
        while i < words.len()
            && matches!(words[i].value.as_str(), "command" | "exec")
            && literal(&words[i])
        {
            let builtin = words[i].value.as_str();
            i += 1;
            if i < words.len() && words[i].value == "--" {
                i += 1;
            } else if i < words.len() && words[i].value.starts_with('-') {
                break;
            }
            if builtin == "exec" && i == words.len() {
                break;
            }
        }
        if i < words.len() && family(&words[i..], depth) {
            let word = &words[i];
            edits.push(Insertion {
                start: word.start,
                end: word.end,
                word: word.raw.clone(),
                env,
            });
        }
    }
    edits
}

fn apply_insertions(command: &str, insertions: Vec<Insertion>) -> Result<Option<String>> {
    ensure!(insertions.len() <= MAX_TOKENS, "too many semantic spans");
    if insertions.is_empty() {
        return Ok(None);
    }
    let mut previous_end = 0;
    for edit in &insertions {
        ensure!(
            edit.start >= previous_end && edit.start < edit.end,
            "unordered or overlapping semantic spans"
        );
        ensure!(
            command.get(edit.start..edit.end) == Some(edit.word.as_str()),
            "semantic span does not match authored executable"
        );
        ensure!(
            edit.env.len() <= MAX_TOKENS && edit.env.iter().all(|name| valid_env_name(name)),
            "invalid forwarded environment name"
        );
        previous_end = edit.end;
    }
    let mut rewritten = String::with_capacity(command.len() + insertions.len() * 32);
    let mut cursor = 0;
    for edit in insertions {
        rewritten.push_str(&command[cursor..edit.start]);
        rewritten.push_str("rch exec --verification");
        for name in edit.env {
            rewritten.push_str(" --forward-env ");
            rewritten.push_str(&name);
        }
        rewritten.push_str(" -- ");
        // Zero-width insertion preserves all authored quoting, redirections,
        // expansion order and operators, including redirects before the tool.
        cursor = edit.start;
    }
    rewritten.push_str(&command[cursor..]);
    Ok(Some(rewritten))
}

#[cfg(test)]
fn apply_plan(command: &str, output: &[u8]) -> Result<Option<String>> {
    use anyhow::Context;
    let plan: Plan = serde_json::from_slice(output).context("invalid semantic planner response")?;
    ensure!(plan.version == 1, "unknown semantic planner version");
    apply_insertions(command, plan.insertions)
}

pub(crate) fn plan_hook_insertions(source: &str) -> Vec<HookInsertion> {
    if source.contains('\0') || source.len() > MAX_COMMAND_BYTES {
        return Vec::new();
    }
    let Ok(tokens) = lex(source) else {
        return Vec::new();
    };
    let Ok(invocs) = invocations(&tokens) else {
        return Vec::new();
    };
    let mut commands = Vec::with_capacity(invocs.len());
    for parts in &invocs {
        let Ok(args) = arguments(parts) else {
            return Vec::new();
        };
        commands.push(args);
    }

    let scoped_structure = tokens
        .iter()
        .any(|token| token.operator && matches!(token.value.as_str(), "&" | "(" | ")"));

    for words in &commands {
        let mut prefix = 0usize;
        while prefix < words.len() {
            let word = &words[prefix];
            if is_assignment(&word.raw) || word.value == "!" {
                prefix += 1;
            } else if matches!(word.value.as_str(), "command" | "exec") {
                prefix += 1;
                while prefix < words.len() && words[prefix].value.starts_with('-') {
                    let option = words[prefix].value.as_str();
                    prefix += 1;
                    if option == "--" {
                        break;
                    }
                    if option == "-a" && word.value == "exec" {
                        prefix += 1;
                    }
                }
            } else {
                break;
            }
        }
        if prefix > 0 && prefix < words.len() && is_stateful_builtin(&words[prefix].value) {
            return Vec::new();
        }
    }

    let has_exports = commands
        .iter()
        .any(|words| words.first().is_some_and(|w| w.value == "export"));
    if has_exports
        && tokens
            .iter()
            .any(|token| token.operator && is_separator(&token.value) && token.value != ";")
    {
        return Vec::new();
    }

    for words in &commands {
        if words
            .first()
            .is_some_and(|w| is_control_or_forbidden(&w.value))
        {
            return Vec::new();
        }
    }

    let mut edits = Vec::new();
    let mut exported: Vec<String> = Vec::new();
    for (component, words) in invocs.iter().zip(commands.iter()) {
        if words.first().is_some_and(|w| w.value == "export") {
            if words.len() == 1 {
                continue;
            }
            for word in &words[1..] {
                let name = match word.raw.split_once('=') {
                    Some((lhs, _)) => lhs.strip_suffix('+').unwrap_or(lhs),
                    None => word.raw.as_str(),
                };
                if !valid_env_name(name) {
                    return Vec::new();
                }
                if !word.raw.contains('=') && !literal(word) {
                    return Vec::new();
                }
                if !exported.iter().any(|existing| existing == name) {
                    exported.push(name.to_owned());
                }
            }
            continue;
        }

        let mut i = 0usize;
        let mut env = exported.clone();
        while i < words.len() && is_assignment(&words[i].raw) {
            let lhs = words[i]
                .raw
                .split_once('=')
                .map_or(words[i].raw.as_str(), |(k, _)| k);
            env.push(lhs.strip_suffix('+').unwrap_or(lhs).to_owned());
            i += 1;
        }
        if i < words.len() && words[i].value == "!" && words[i].raw == "!" {
            i += 1;
        }
        while i < words.len()
            && matches!(words[i].value.as_str(), "command" | "exec")
            && literal(&words[i])
        {
            let builtin = words[i].value.as_str();
            i += 1;
            if i < words.len() && words[i].value == "--" {
                i += 1;
            } else if i < words.len() && words[i].value.starts_with('-') {
                break;
            }
            if builtin == "exec" && i == words.len() {
                break;
            }
        }
        // Cargo's classifier owns its output and source-editing contracts. A
        // declined Cargo operation must not re-enter through general verification.
        let verification =
            i < words.len() && posix_basename(&words[i].value) != "cargo" && family(&words[i..], 0);
        let hook_candidate = i < words.len()
            && literal(&words[i])
            && !is_assignment(&words[i].raw)
            && !words[i].value.starts_with('-')
            && !matches!(words[i].value.as_str(), "!" | "time");
        if verification || hook_candidate {
            let word = &words[i];
            let first = tokens
                .iter()
                .position(|t| t.start == component[0].start)
                .unwrap_or(0);
            let last = tokens
                .iter()
                .position(|t| t.start == component.last().map_or(0, |c| c.start))
                .unwrap_or(0);
            let piped = (first > 0 && matches!(tokens[first - 1].value.as_str(), "|" | "|&"))
                || (last + 1 < tokens.len()
                    && matches!(tokens[last + 1].value.as_str(), "|" | "|&"));
            let native_eligible = env.is_empty()
                && !scoped_structure
                && !piped
                && !component.iter().any(|token| token.operator)
                && !matches!(
                    posix_basename(&word.value),
                    "rtk" | "bash" | "sh" | "env" | "nice" | "timeout"
                );
            edits.push(HookInsertion {
                start: word.start,
                end: word.end,
                command_end: words.last().map_or(word.end, |last_word| last_word.end),
                word: word.raw.clone(),
                argv: words[i..]
                    .iter()
                    .map(|arg| ArgumentSpan {
                        start: arg.start,
                        end: arg.end,
                    })
                    .collect(),
                env,
                verification,
                native_eligible,
            });
        }
    }
    edits
}

fn apply_hook_insertions(
    command: &str,
    plan: HookPlan,
    config: &rch_common::RchConfig,
    require_remote: bool,
) -> Result<Option<String>> {
    ensure!(plan.version == 2, "unknown structural hook version");
    ensure!(
        plan.insertions.len() <= MAX_TOKENS,
        "too many structural hook spans"
    );
    let mut previous_end = 0;
    for edit in &plan.insertions {
        ensure!(
            edit.start >= previous_end && edit.start < edit.end && edit.end <= edit.command_end,
            "unordered or overlapping hook components"
        );
        ensure!(
            command.get(edit.start..edit.end) == Some(edit.word.as_str())
                && command.get(edit.start..edit.command_end).is_some(),
            "hook component does not match authored command"
        );
        ensure!(
            edit.env.len() <= MAX_TOKENS && edit.env.iter().all(|name| valid_env_name(name)),
            "invalid hook environment name"
        );
        ensure!(
            !edit.native_eligible || edit.env.is_empty(),
            "native hook component cannot discard forwarded environment"
        );
        ensure!(
            !edit.argv.is_empty()
                && edit.argv.len() <= MAX_TOKENS
                && edit.argv[0].start == edit.start
                && edit.argv[0].end == edit.end,
            "hook argv must start at the authored executable"
        );
        let mut argument_end = edit.start;
        for argument in &edit.argv {
            ensure!(
                argument.start >= argument_end
                    && argument.start < argument.end
                    && argument.end <= edit.command_end
                    && command.get(argument.start..argument.end).is_some(),
                "invalid hook argument span"
            );
            argument_end = argument.end;
        }
        ensure!(
            argument_end == edit.command_end,
            "incomplete hook argument spans"
        );
        previous_end = edit.command_end;
    }
    if !config.general.enabled || config.general.force_local {
        return Ok(None);
    }
    let threshold = if config.general.force_remote {
        0.0
    } else {
        config.compilation.confidence_threshold
    };
    let mut rewritten = String::with_capacity(command.len());
    let mut cursor = 0;
    let mut changed = false;
    for edit in plan.insertions {
        let component = edit
            .argv
            .iter()
            .map(|argument| &command[argument.start..argument.end])
            .collect::<Vec<_>>()
            .join(" ");
        let native = super::classify_command(&component);
        if !native.is_compilation && super::hook_requires_remote_build(&component) {
            continue;
        }
        if native.is_compilation
            && (native.confidence < threshold
                || native
                    .kind
                    .is_some_and(|kind| !config.execution.is_allowed(kind.command_base())))
        {
            continue;
        }
        let use_native = edit.native_eligible
            && native.is_compilation
            && native.command_prefix.is_none()
            && native.extracted_command.is_none();
        if !use_native && !edit.verification && !native.is_compilation {
            continue;
        }
        rewritten.push_str(&command[cursor..edit.start]);
        rewritten.push_str(if use_native {
            "rch exec"
        } else {
            "rch exec --verification"
        });
        if require_remote {
            rewritten.push_str(" --require-remote");
        }
        for name in edit.env {
            rewritten.push_str(" --forward-env ");
            rewritten.push_str(&name);
        }
        rewritten.push_str(" -- ");
        cursor = edit.start;
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    rewritten.push_str(&command[cursor..]);
    Ok(Some(rewritten))
}

#[cfg(test)]
fn apply_hook_plan(
    command: &str,
    output: &[u8],
    config: &rch_common::RchConfig,
    require_remote: bool,
) -> Result<Option<String>> {
    use anyhow::Context;
    let plan: HookPlan =
        serde_json::from_slice(output).context("invalid structural hook response")?;
    apply_hook_insertions(command, plan, config, require_remote)
}

fn check_test_fault() -> Result<()> {
    if let Ok(fault) = std::env::var("RCH_INTERNAL_TEST_PLANNER_FAULT")
        && !fault.is_empty()
    {
        anyhow::bail!("injected semantic planner fault: {fault}");
    }
    Ok(())
}

/// Return an authored-shell rewrite, or `None` on a semantic/grammar miss.
/// Executes synchronously in-process with zero external process dependencies.
pub(super) fn plan_sync(command: &str) -> Result<Option<String>> {
    if command.len() > MAX_COMMAND_BYTES || command.contains('\0') || !is_candidate(command) {
        return Ok(None);
    }
    check_test_fault()?;
    apply_insertions(command, plan_insertions(command, 0, false))
}

/// Async entry point retained for hook/exec/shim call-site compatibility.
pub(super) async fn plan(command: &str) -> Result<Option<String>> {
    plan_sync(command)
}

/// Select a backend per structurally parsed component. Used for agent hook
/// compounds and candidate fallbacks; runs in-process in pure Rust.
pub(super) async fn plan_for_hook(
    command: &str,
    config: &rch_common::RchConfig,
) -> Result<Option<String>> {
    if command.len() > MAX_COMMAND_BYTES || command.contains('\0') {
        return Ok(None);
    }
    check_test_fault()?;
    let plan = HookPlan {
        version: 2,
        insertions: plan_hook_insertions(command),
    };
    apply_hook_insertions(
        command,
        plan,
        config,
        super::exec_requires_remote() || super::role_requires_remote(config.general.role),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_placement_is_distinct_from_native_build_and_ordinary_arguments() {
        use rch_common::invocation::CommandSpec;
        for source in [
            "cargo test",
            "cargo +nightly test",
            "go test ./...",
            "node --test suite.js",
            "swift test",
            "npm test",
            "pnpm run test:unit",
            "bun test",
            "npx --no-install vitest run",
            "npm exec jest",
            "playwright test",
            "make test-unit",
            "rtk cargo test",
        ] {
            let command = CommandSpec::Argv(shell_words::split(source).unwrap());
            assert!(
                prove_workload(&command).unwrap().unwrap().is_test,
                "{source}"
            );
        }
        for source in [
            "cargo build",
            "cargo check",
            "go build",
            "swift build",
            "npm run build",
            "pnpm run lint",
            "bun run build",
            "npx tsc",
            "make",
            "make check",
        ] {
            let command = CommandSpec::Argv(shell_words::split(source).unwrap());
            assert!(
                !prove_workload(&command).unwrap().unwrap().is_test,
                "{source}"
            );
        }
        for source in [
            "node script.js --test",
            "mypy pytest",
            "printf 'cargo test'",
            "pytest --help",
        ] {
            let command = CommandSpec::Argv(shell_words::split(source).unwrap());
            assert!(prove_workload(&command).unwrap().is_none(), "{source}");
        }
    }

    #[test]
    fn module_selection_consumes_option_operands_and_stops_at_the_program() {
        for args in [
            vec!["-m", "pytest", "-m", "unittest"],
            vec!["-W", "ignore", "-X", "dev", "-m", "pytest"],
            vec!["-Wignore", "-Xdev", "-m", "pytest"],
        ] {
            assert_eq!(selected_test_module(&args), Some("pytest"));
        }
        for args in [
            vec!["script.py", "-m", "pytest"],
            vec!["-c", "pass", "-m", "pytest"],
            vec!["-W", "-m", "pytest"],
            vec!["-X", "-m", "pytest"],
            vec!["--", "-m", "pytest"],
            vec!["--version", "-m", "pytest"],
        ] {
            assert_eq!(selected_test_module(&args), None);
        }
    }

    #[test]
    fn workload_proof_checks_leaf_identity_and_preserves_literal_shell_source() {
        use rch_common::invocation::CommandSpec;
        for args in [
            vec!["rtk", "proxy", "pytest", "-m", "unittest"],
            vec![
                "rtk",
                "proxy",
                "bash",
                "-c",
                "  exec -- pytest -q 'literal ; $HOME'  ",
            ],
            vec!["rtk", "cargo", "test"],
            vec!["make"],
        ] {
            let command = CommandSpec::Argv(args.iter().map(|arg| (*arg).into()).collect());
            let proof = prove_workload(&command).unwrap().unwrap();
            let expected = if args.contains(&"cargo") {
                "cargo"
            } else if args.contains(&"make") {
                "make"
            } else {
                "pytest"
            };
            assert_eq!(proof.policy_base, expected);
            if args.contains(&"bash") {
                let bound = proof.bind(&command, "/share/a b/bin/pytest").unwrap();
                assert_eq!(
                    bound,
                    CommandSpec::Argv(vec![
                        "rtk".into(),
                        "proxy".into(),
                        "bash".into(),
                        "-c".into(),
                        "  exec -- '/share/a b/bin/pytest' -q 'literal ; $HOME'  ".into()
                    ])
                );
            }
        }
        for source in [
            "pytest; id",
            "false && pytest",
            "pytest || true",
            "pytest $ARGS",
            "exec pytest > out",
            "X=1 pytest",
            "pytest\ntrue",
            "pytest;",
            "exec -a disguised pytest",
        ] {
            let command = CommandSpec::Argv(vec![
                "rtk".into(),
                "proxy".into(),
                "bash".into(),
                "-c".into(),
                source.into(),
            ]);
            assert!(!matches!(prove_workload(&command), Ok(Some(_))), "{source}");
        }
        for args in [
            vec!["printf", "%s", "pytest"],
            vec!["mypy", "pytest.py"],
            vec!["node", "script.js", "--test"],
        ] {
            let command = CommandSpec::Argv(args.into_iter().map(str::to_owned).collect());
            assert!(prove_workload(&command).unwrap().is_none());
        }
    }

    fn rewrite(command: &str) -> String {
        plan_sync(command)
            .unwrap()
            .unwrap_or_else(|| command.to_owned())
    }

    fn sh_quote(s: &str) -> String {
        shell_escape::unix::escape(std::borrow::Cow::Borrowed(s)).into_owned()
    }

    #[test]
    fn validates_schema_and_utf8_spans() {
        let command = "printf é; pytest -q";
        let output =
            br#"{"version":1,"insertions":[{"start":11,"end":17,"word":"pytest","env":[]}]}"#;
        assert_eq!(
            apply_plan(command, output).unwrap().unwrap(),
            "printf é; rch exec --verification -- pytest -q"
        );
        for output in [
            r#"{"version":2,"insertions":[]}"#,
            r#"{"version":1,"insertions":[],"grant":true}"#,
            r#"{"version":1,"insertions":[{"start":8,"end":17,"word":"pytest","env":[]}]}"#,
            r#"{"version":1,"insertions":[{"start":11,"end":17,"word":"pytest","env":["X;id"]}]}"#,
            r#"{"version":1,"insertions":[{"start":11,"end":17,"word":"pytest","env":[]},{"start":11,"end":17,"word":"pytest","env":[]}]}"#,
        ] {
            assert!(apply_plan(command, output.as_bytes()).is_err(), "{output}");
        }
    }

    #[test]
    fn keeps_original_bytes_and_forwards_prefix_environment() {
        let output = br#"{"version":1,"insertions":[{"start":6,"end":12,"word":"pytest","env":["X"]},{"start":16,"end":18,"word":"go","env":[]}]}"#;
        assert_eq!(
            apply_plan("X='a' pytest && go test", output)
                .unwrap()
                .unwrap(),
            "X='a' rch exec --verification --forward-env X -- pytest && rch exec --verification -- go test"
        );
        assert!(!is_candidate("git status"));
        assert!(!is_candidate("git commit -m 'good algorithm on ubuntu'"));
        assert!(!is_candidate(&"x".repeat(MAX_COMMAND_BYTES + 1)));
    }

    #[tokio::test]
    async fn embedded_helper_plans_without_sibling_imports() {
        assert_eq!(
            plan("cd pkg && python3 -m pytest -q 2>&1 | tee out")
                .await
                .unwrap()
                .unwrap(),
            "cd pkg && rch exec --verification -- python3 -m pytest -q 2>&1 | tee out"
        );
        assert!(plan("printf 'pytest'").await.unwrap().is_none());
    }

    #[test]
    fn nested_exports_and_conditionals_have_one_shell_owner() {
        let inner = "export GOTOOLCHAIN=local GOSUMDB=off GOFLAGS=-mod=mod \
            GOPROXY=file:///fixture/module-proxy \
            RCH_ACCEPT_LITERAL='literal value ; $HOME 中文'; \
            go test -v -count=1 ./... && node --test probe.test.cjs";
        for source in [
            inner,
            "false && export X=wrong; go test || node --test probe.test.cjs",
        ] {
            assert_eq!(rewrite(source), source);
            for prefix in [
                "rtk proxy sh -c ",
                "rtk proxy bash -c ",
                "rtk run -c ",
                "rtk run ",
            ] {
                let command = format!("{prefix}{}", sh_quote(source));
                assert_eq!(
                    rewrite(&command),
                    format!("rch exec --verification -- {command}")
                );
                assert!(plan_insertions(&command, 0, false)[0].env.is_empty());
            }
        }
        for source in [
            "(export X=1); go test",
            "export X=1 | go test",
            "export X=1 & go test",
            "export X=1; go test | node --test",
            "export -n X; go test && node --test",
            "export X=1; eval 'go test'",
            "export X=1; if true; then go test; fi",
        ] {
            let command = format!("rtk proxy sh -c {}", sh_quote(source));
            assert_eq!(rewrite(&command), command);
        }
    }

    #[test]
    fn rtk_literal_export_quoted_segments() {
        let inner = "export GOTOOLCHAIN=local GOSUMDB=off GOFLAGS=-mod=mod \
            GOPROXY=file:///mnt/vibe-coding-share/scratch/\
            rch-rtk-live-01a1387e-20261015T044808Z-00d4c2/module-proxy \
            RCH_ACCEPT_LITERAL='literal value ; $HOME 中文'; \
            /usr/local/go/bin/go test -v -count=1 ./...";
        for prefix in [
            "rtk run -c ",
            "rtk run ",
            "rtk proxy sh -c ",
            "rtk proxy bash -c ",
        ] {
            let command = format!("{prefix}{}", sh_quote(inner));
            assert_eq!(
                rewrite(&command),
                format!("rch exec --verification -- {command}")
            );
        }
        for value in [
            inner,
            "'go' test",
            "literal \\\" quote",
            "'$HOME' ; `data` * [x] {a,b} ~ 中文",
        ] {
            let raw = sh_quote(value);
            let words = lex(&raw).unwrap();
            assert_eq!(words.len(), 1);
            assert!(literal(&words[0]), "{raw}");
            assert_eq!(words[0].value, value);
        }
    }

    #[test]
    fn rtk_dynamic_and_unsupported_shell_sources_still_miss() {
        let quoted_dynamic_tool = format!("rtk run -c {}", sh_quote("export X=x; \"$TOOL\" test"));
        let quoted_if = format!("rtk proxy sh -c {}", sh_quote("if true; then go test; fi"));
        let quoted_eval = format!("rtk proxy sh -c {}", sh_quote("eval 'go test'"));
        let quoted_printf = format!("rtk run -c {}", sh_quote("printf '%s' 'go test $HOME'"));
        for command in [
            "rtk run -c \"export X='$HOME'; go test\"",
            "rtk run -c 'go test '$SUFFIX",
            "rtk run -c 'go test '$(printf ./...)",
            "rtk run -c 'go test '`printf ./...`",
            "rtk run -c $'go test'",
            "rtk run -c *.sh",
            "rtk run -c 'go test",
            quoted_dynamic_tool.as_str(),
            quoted_if.as_str(),
            quoted_eval.as_str(),
            quoted_printf.as_str(),
        ] {
            assert_eq!(rewrite(command), command, "{command}");
        }
    }

    #[test]
    fn rtk_046_shell_proxy_and_filtered_workloads() {
        for command in [
            "rtk run -c 'cargo build --release'",
            "rtk run --command='go test ./...'",
            "rtk run 'export A=literal; /usr/local/go/bin/go test ./...'",
            "rtk run go test ./...",
            "rtk proxy sh -c 'go test ./... && node --test probe.test.cjs'",
            "rtk --ultra-compact cargo test --offline -- --nocapture",
            "rtk go test ./...",
            "rtk go build ./...",
            "rtk test bun test",
            "rtk err bun build entry.ts",
            "rtk summary bun build entry.ts",
            "rtk proxy /usr/local/go/bin/go test ./...",
            "rtk test /opt/bun/bin/bun test",
            "rtk cargo build --release",
        ] {
            assert_eq!(
                rewrite(command),
                format!("rch exec --verification -- {command}"),
                "{command}"
            );
        }
        for command in [
            "rtk run -c 'printf cargo; exit 7'",
            "rtk proxy git status",
            "rtk git status",
            "rtk git commit -m 'fix go test timeout'",
            "rtk run 'echo go test'",
            "rtk go --help",
            "rtk cargo --version",
        ] {
            assert_eq!(rewrite(command), command, "{command}");
        }
    }

    #[test]
    fn sibling_families_and_rch_extensions() {
        let commands = [
            "go test ./...",
            "go vet ./...",
            "go build ./cmd/server",
            "npm test",
            "npm --prefix web run build",
            "npm --prefix=web run test:unit",
            "pnpm run typecheck",
            "pnpm --filter web test",
            "pnpm -r run lint",
            "bun test",
            "bun run build",
            "bun typecheck",
            "bun x tsc --noEmit",
            "node --test test/example.test.js",
            "node --test=foo",
            "python3 -m pytest -q",
            "python -m unittest discover",
            "python3.12 -I -m pytest",
            "uv run pytest -q",
            "uv run --project web python -m unittest",
            "cargo test --locked",
            "cargo check --locked",
            "cargo build --locked",
            "cargo clippy --locked",
            "cargo +nightly test",
            "make test",
            "make test-unit",
            "make -C web check",
            "/usr/local/go/bin/go test ./...",
            "PATH=$HOME/bin:$PATH go test ./...",
            "swift test --parallel",
            "swift build -c release",
            "rtk swift test",
            "tools/rtk proxy swift build -c debug",
            "env -C . go test ./...",
            "env SECRET=value go test ./...",
            "env X=\"$VALUE\" go test ./...",
            "command go test ./...",
            "exec pytest -q",
            "bash -c 'go test ./...'",
            "sh -lc 'cd web && npm test'",
            "timeout --kill-after=5s 30s go test ./...",
            "nice -n 3 pytest",
            "npx --package jest@30 jest fixture.test.cjs",
            "npm exec -- tsc --noEmit",
            "pnpm exec playwright test",
            "bunx vitest run",
            "prettier --check .",
            "vite build",
            "eslint .",
            "./scripts/run_tests.sh",
        ];
        for command in commands {
            assert_eq!(plan_insertions(command, 0, false).len(), 1, "{command}");
            assert!(
                rewrite(command).contains("rch exec --verification"),
                "{command}"
            );
        }
    }

    #[test]
    fn unknown_data_opaque_and_already_rewritten_unchanged() {
        let commands = [
            "git status",
            "printf 'pytest'",
            "echo go test",
            "npm install",
            "bun dev",
            "python app.py",
            "uv sync",
            "swift run",
            "prettier --write .",
            "rch exec --verification -- pytest",
            "env X=1 rch exec -- pytest",
            "go $OP ./...",
            "${TOOL} test",
            "'go test'",
            "command -v pytest",
            "exec -a other pytest",
            "if true; then pytest; fi",
            "for x in 1; do pytest; done",
            "{ pytest; }",
            "f() { pytest; }; f",
            "alias pytest=other; pytest",
            "eval 'pytest'",
            "source x; pytest",
            "pytest <(printf x)",
            "pytest <<EOF\nx\nEOF",
            "pytest # comment",
            "pytest\necho done",
            "pytest &&",
            "pytest 'broken",
            "pytest >",
            "pytest $(unterminated",
            "pytest | | echo x",
            "(pytest",
            "pytest )",
            "printf $(pytest)",
            "bash -c \"pytest $ARGS\"",
        ];
        for command in commands {
            assert_eq!(rewrite(command), command, "{command}");
        }
    }

    #[test]
    fn exact_authored_structure_and_spans() {
        let command =
            "printf é; cd \"web dir\" && X=\"a b\" pytest 2>&1 | tee out; go test ./...>last &";
        assert_eq!(
            rewrite(command),
            "printf é; cd \"web dir\" && X=\"a b\" rch exec --verification --forward-env X -- pytest 2>&1 | tee out; rch exec --verification -- go test ./...>last &"
        );
        assert_eq!(
            rewrite("2>err pytest -q"),
            "2>err rch exec --verification -- pytest -q"
        );
        assert_eq!(
            rewrite("pytest >out -q"),
            "rch exec --verification -- pytest >out -q"
        );
        assert_eq!(
            rewrite("(pytest && go test)"),
            "(rch exec --verification -- pytest && rch exec --verification -- go test)"
        );
    }

    #[test]
    fn planning_is_pure_and_never_evaluates_substitutions() {
        let fixture = tempfile::Builder::new()
            .prefix("rch-semantic-isolation-")
            .tempdir()
            .unwrap()
            .keep();
        let marker = fixture.join("must-not-exist");
        let command = format!("pytest $(touch {})", marker.display());
        let rewritten = plan_sync(&command).unwrap().unwrap();
        assert!(rewritten.starts_with("rch exec --verification -- pytest"));
        assert!(
            !marker.exists(),
            "planning must never evaluate substitutions"
        );
    }

    #[test]
    fn exports_with_ambiguous_scope_stay_unchanged() {
        for command in [
            "export X=1 && pytest",
            "(export X=1); pytest",
            "export X=1 | pytest",
            "false && export X=1; pytest",
            "export -n X; pytest",
            "export $NAMES; pytest",
            "export \"X=$VALUE\"; pytest",
            "export X=1; unset X; pytest",
            "set -a; X=1; pytest",
            "declare -x X=1; pytest",
            "command export X=1; pytest",
            "command -- export TEST_X=expected; pytest -q",
            "command -p export TEST_X=expected; pytest -q",
            "command -- command -- export TEST_X=expected; pytest -q",
            "X=1 export X; pytest",
            "export X+; pytest",
        ] {
            assert_eq!(rewrite(command), command, "{command}");
        }
    }

    #[test]
    fn enforces_bounds_and_limits() {
        assert!(
            plan_sync(&format!("pytest {}", "x".repeat(MAX_COMMAND_BYTES)))
                .unwrap()
                .is_none()
        );
        assert!(
            plan_sync(&format!("{}pytest{}", "(".repeat(30), ")".repeat(30)))
                .unwrap()
                .is_none()
        );
        assert!(
            plan_sync(&format!("pytest {}", "x ".repeat(5000)))
                .unwrap()
                .is_none()
        );
        assert!(plan_sync("pytest\0bad").unwrap().is_none());
    }

    #[test]
    fn node_leading_options_and_boundaries_match_shared_verification_contract() {
        for command in [
            "node --import 'setup with spaces.mjs' --test 'literal ; $HOME' ''",
            "node --require setup.cjs --test tests/unit.cjs",
            "node -r setup.cjs --test",
            "node -rsetup.cjs --test",
            "node --loader custom-loader --test",
            "node --experimental-loader custom-loader --test",
            "node --require=setup.cjs --import=setup.mjs --loader=loader --test",
            "node --no-warnings --trace-warnings --enable-source-maps --test",
            "node --test-name-pattern='some test' --test-skip-pattern slow --test",
            "node --test-concurrency 2 --test-timeout=5000 --test-shard 1/2 --test",
            "node --test-only --test-force-exit --test-reporter tap --test=tests/unit.cjs",
            "/usr/bin/node --import setup.mjs --test",
        ] {
            for prefix in ["", "rtk proxy ", "env CI=1 "] {
                let source = format!("{prefix}{command}");
                assert_eq!(
                    plan_sync(&source).unwrap().as_deref(),
                    Some(format!("rch exec --verification -- {source}").as_str()),
                    "{source}"
                );
            }
            let nested = format!("rtk run -c {}", shell_escape::escape(command.into()));
            assert_eq!(
                plan_sync(&nested).unwrap().as_deref(),
                Some(format!("rch exec --verification -- {nested}").as_str()),
                "{nested}"
            );
        }

        for command in [
            "node app.js --test",
            "node --require setup.cjs app.js --test",
            "node --require --test app.js",
            "node --import --test",
            "node -r --test",
            "node --test-name-pattern --test",
            "node --import= --test",
            "node --loader --test",
            "node --test-reporter custom.mjs --test",
            "node --test-reporter --test",
            "node --test=",
            "node -- --test",
            "node --watch --test",
            "node --unknown-option --test",
            "node --no-warnings=yes --test",
            "node --import $MODULE --test",
            "node --eval 'console.log(1)' --test",
            "node --print '1' --test",
        ] {
            assert!(plan_sync(command).unwrap().is_none(), "{command}");
        }
    }

    #[tokio::test]
    async fn structural_hook_selects_each_backend_independently_of_stage_order() {
        let config = rch_common::RchConfig::default();
        for (source, expected) in [
            (
                "pytest -q && cargo test",
                "rch exec --verification -- pytest -q && rch exec -- cargo test",
            ),
            (
                "cargo test && pytest -q",
                "rch exec -- cargo test && rch exec --verification -- pytest -q",
            ),
            (
                "cd 'web dir' && pytest -q && cargo check",
                "cd 'web dir' && rch exec --verification -- pytest -q && rch exec -- cargo check",
            ),
            (
                "cargo check && cargo test",
                "rch exec -- cargo check && rch exec -- cargo test",
            ),
            (
                "pytest || node --import setup.mjs --test t.cjs",
                "rch exec --verification -- pytest || rch exec -- node --import setup.mjs --test t.cjs",
            ),
            (
                "rtk run 'pytest && cargo test' && cargo check",
                "rch exec --verification -- rtk run 'pytest && cargo test' && rch exec -- cargo check",
            ),
            (
                "cargo test | tee log",
                "rch exec --verification -- cargo test | tee log",
            ),
            (
                "X='a b' cargo test && pytest",
                "X='a b' rch exec --verification --forward-env X -- cargo test && rch exec --verification -- pytest",
            ),
        ] {
            assert_eq!(
                plan_for_hook(source, &config).await.unwrap().as_deref(),
                Some(expected),
                "{source}"
            );
        }
        for source in [
            "eval 'pytest' && cargo test",
            "if true; then pytest; fi && cargo test",
            "export X=1 && pytest; cargo test",
        ] {
            assert!(
                plan_for_hook(source, &config).await.unwrap().is_none(),
                "{source}"
            );
        }
        assert!(!needs_structure("cargo test"));
        assert!(!needs_structure("git status && git diff"));
        assert!(needs_structure("pytest && cargo test"));
    }

    #[tokio::test]
    async fn structural_hook_preserves_native_policy_without_shared_bypass() {
        let mut config = rch_common::RchConfig::default();
        config.execution.allowlist.retain(|tool| tool != "cargo");
        assert_eq!(
            plan_for_hook("pytest && cargo test", &config)
                .await
                .unwrap()
                .as_deref(),
            Some("rch exec --verification -- pytest && cargo test")
        );
        assert!(
            plan_for_hook("cargo test | tee log", &config)
                .await
                .unwrap()
                .is_none()
        );
        for source in ["cargo >log test && pytest", "cargo 2>errors test && pytest"] {
            assert_eq!(
                plan_for_hook(source, &config).await.unwrap().as_deref(),
                Some(
                    source
                        .replace("&& pytest", "&& rch exec --verification -- pytest")
                        .as_str()
                ),
                "{source}"
            );
        }
        config.general.force_local = true;
        assert!(
            plan_for_hook("pytest && cargo test", &config)
                .await
                .unwrap()
                .is_none()
        );
        config.general.force_local = false;
        config.general.enabled = false;
        assert!(
            plan_for_hook("pytest && cargo test", &config)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn structural_hook_rejects_invalid_full_plan_before_any_rewrite() {
        let source = "pytest && cargo test";
        let config = rch_common::RchConfig::default();
        let valid = serde_json::json!({"version":2,"insertions":[
            {"start":0,"end":6,"command_end":6,"word":"pytest","argv":[{"start":0,"end":6}],"env":[],"verification":true,"native_eligible":true},
            {"start":10,"end":15,"command_end":20,"word":"cargo","argv":[{"start":10,"end":15},{"start":16,"end":20}],"env":[],"verification":true,"native_eligible":true}
        ]});
        assert_eq!(
            apply_hook_plan(source, &serde_json::to_vec(&valid).unwrap(), &config, false)
                .unwrap()
                .as_deref(),
            Some("rch exec --verification -- pytest && rch exec -- cargo test")
        );
        assert_eq!(
            apply_hook_plan(source, &serde_json::to_vec(&valid).unwrap(), &config, true)
                .unwrap()
                .as_deref(),
            Some(
                "rch exec --verification --require-remote -- pytest && rch exec --require-remote -- cargo test"
            )
        );
        let mut wrong_version = valid.clone();
        wrong_version["version"] = 1.into();
        let mut out_of_bounds = valid.clone();
        out_of_bounds["insertions"][1]["command_end"] = 999.into();
        let mut overlap = valid.clone();
        overlap["insertions"][1]["start"] = 1.into();
        let mut unsafe_env = valid.clone();
        unsafe_env["insertions"][1]["env"] = serde_json::json!(["X;id"]);
        let mut dropped_env = valid.clone();
        dropped_env["insertions"][1]["env"] = serde_json::json!(["CI"]);
        let mut overlapping_argv = valid.clone();
        overlapping_argv["insertions"][1]["argv"][1]["start"] = 14.into();
        let mut missing_argv = valid.clone();
        missing_argv["insertions"][1]["argv"] = serde_json::json!([]);
        let mut shortened_argv = valid.clone();
        shortened_argv["insertions"][1]["argv"][1]["end"] = 19.into();
        let mut forged_word = valid;
        forged_word["insertions"][1]["word"] = "pytest".into();
        for invalid in [
            wrong_version,
            out_of_bounds,
            overlap,
            unsafe_env,
            dropped_env,
            overlapping_argv,
            missing_argv,
            shortened_argv,
            forged_word,
        ] {
            assert!(
                apply_hook_plan(
                    source,
                    &serde_json::to_vec(&invalid).unwrap(),
                    &config,
                    false
                )
                .is_err(),
                "{invalid}"
            );
        }
    }
}
