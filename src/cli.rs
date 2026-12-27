//! Command line front-end: a port of the Python argparse CLI.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::core::{ReplayInfo, parse_all_replays};
use crate::export::{
    ReplayFilter, StatisticsFormat, export_replay_as_zip, export_replays_as_zips,
    export_statistics, filter_replays, import_zip, parse_filter,
};
use crate::log::{LogLevel, log_error, log_warning, set_log_level};
use crate::text::{display_width, path_from_utf8, path_to_utf8};
use crate::value::{Value, py_repr};
use crate::zip::{DEFAULT_LEVEL, MAX_LEVEL, MIN_LEVEL};

// --- streams ----------------------------------------------------------------

/// Python opens its standard streams in text mode on Windows, so every "\n"
/// that reaches them becomes CRLF.
fn crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        if ch == '\n' {
            out.push('\r');
        }
        out.push(ch);
    }
    out
}

fn print_out(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(crlf(text).as_bytes());
    let _ = out.write_all(b"\r\n");
    let _ = out.flush();
}

fn print_out_raw(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(crlf(text).as_bytes());
    let _ = out.flush();
}

fn print_err(text: &str) {
    let mut out = std::io::stderr();
    let _ = out.write_all(crlf(text).as_bytes());
    let _ = out.write_all(b"\r\n");
    let _ = out.flush();
}

/// Python's repr() for the strings the CLI can see.
fn repr(text: &str) -> String {
    py_repr(&Value::from_str(text))
}

// --- argparse model ---------------------------------------------------------

const HELP_WIDTH: usize = 78;
const MAX_HELP_POSITION: usize = 24;
const SECTION_INDENT: usize = 2;
const EXIT_USAGE: i32 = 2;

// The full argparse vocabulary is modeled even though this CLI only builds a
// subset of it.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NargsKind {
    None,
    Zero,
    Optional,
    ZeroOrMore,
    OneOrMore,
    Remainder,
    Parser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Store,
    StoreTrue,
    Help,
    Append,
    Subparsers,
}

#[derive(Debug, Clone)]
struct SubCommand {
    name: String,
    help: String,
    parser: usize,
}

#[derive(Debug, Clone)]
struct Action {
    dest: String,
    option_strings: Vec<String>,
    nargs: NargsKind,
    kind: ActionKind,
    help: String,
    metavar: String,
    choices: Vec<String>,
    subcommands: Vec<SubCommand>,
    required: bool,
}

impl Action {
    fn new(dest: &str) -> Action {
        Action {
            dest: dest.to_string(),
            option_strings: Vec::new(),
            nargs: NargsKind::None,
            kind: ActionKind::Store,
            help: String::new(),
            metavar: String::new(),
            choices: Vec::new(),
            subcommands: Vec::new(),
            required: false,
        }
    }
}

#[derive(Debug, Clone)]
struct Parser {
    prog: String,
    description: String,
    actions: Vec<Action>,
}

/// Every parser of the command line, addressed by index so sub-commands can
/// point at each other without ownership cycles.
struct Reporter {
    parsers: Vec<Parser>,
    root: usize,
}

impl Reporter {
    fn parser(&self, id: usize) -> &Parser {
        &self.parsers[id]
    }
}

#[derive(Debug, Clone)]
struct ArgError {
    parser: usize,
    action: String,
    message: String,
}

impl ArgError {
    fn render(&self) -> String {
        if self.action.is_empty() {
            return self.message.clone();
        }
        format!("argument {}: {}", self.action, self.message)
    }
}

fn join(items: &[String], separator: &str) -> String {
    items.join(separator)
}

fn pad(count: usize) -> String {
    " ".repeat(count)
}

fn argument_name(action: &Action) -> String {
    if !action.option_strings.is_empty() {
        return join(&action.option_strings, "/");
    }
    if !action.metavar.is_empty() {
        return action.metavar.clone();
    }
    action.dest.clone()
}

fn find_option<'a>(parser: &'a Parser, name: &str) -> Option<&'a Action> {
    for action in &parser.actions {
        for option in &action.option_strings {
            if option == name {
                return Some(action);
            }
        }
    }
    None
}

// --- nargs patterns ---------------------------------------------------------

fn nargs_pattern(action: &Action) -> String {
    let pattern = match action.nargs {
        NargsKind::None => "(-*A-*)",
        NargsKind::Zero => "(-*-*)",
        NargsKind::Optional => "(-*A?-*)",
        NargsKind::ZeroOrMore => "(-*[A-]*)",
        NargsKind::OneOrMore => "(-*A[A-]*)",
        NargsKind::Remainder => "([-AO]*)",
        NargsKind::Parser => "(-*A[-AO]*)",
    };
    if action.option_strings.is_empty() {
        return pattern.to_string();
    }
    // Option arguments never contain the "--" marker: drop every "-*" pair and
    // every remaining single '-'.
    let chars: Vec<char> = pattern.chars().collect();
    let mut stripped = String::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if i + 1 < chars.len() && chars[i] == '-' && chars[i + 1] == '*' {
            i += 2;
            continue;
        }
        if chars[i] == '-' {
            i += 1;
            continue;
        }
        stripped.push(chars[i]);
        i += 1;
    }
    stripped
}

#[derive(Debug, Clone, Copy)]
struct PatternToken {
    is_class: bool,
    literal: char,
    class_a: bool,
    class_o: bool,
    class_dash: bool,
    quantifier: char,
}

fn token_matches(token: &PatternToken, symbol: char) -> bool {
    if !token.is_class {
        return token.literal == symbol;
    }
    match symbol {
        'A' => token.class_a,
        'O' => token.class_o,
        _ => token.class_dash,
    }
}

fn compile_tokens(pattern: &str) -> Vec<PatternToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '(' || chars[i] == ')' {
            i += 1;
            continue;
        }
        let mut token = PatternToken {
            is_class: false,
            literal: '\0',
            class_a: false,
            class_o: false,
            class_dash: false,
            quantifier: '\0',
        };
        if chars[i] == '[' {
            token.is_class = true;
            i += 1;
            while i < chars.len() && chars[i] != ']' {
                match chars[i] {
                    'A' => token.class_a = true,
                    'O' => token.class_o = true,
                    '-' => token.class_dash = true,
                    _ => {}
                }
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
        } else {
            token.literal = chars[i];
            i += 1;
        }
        if i < chars.len() && matches!(chars[i], '?' | '*' | '+') {
            token.quantifier = chars[i];
            i += 1;
        }
        tokens.push(token);
    }
    tokens
}

fn match_tokens(
    tokens: &[PatternToken],
    index: usize,
    symbol: &[char],
    position: usize,
    end: usize,
) -> bool {
    if index == tokens.len() {
        return position == end;
    }
    let token = tokens[index];
    if token.quantifier == '\0' {
        return position < end
            && token_matches(&token, symbol[position])
            && match_tokens(tokens, index + 1, symbol, position + 1, end);
    }
    if token.quantifier == '?' {
        if position < end
            && token_matches(&token, symbol[position])
            && match_tokens(tokens, index + 1, symbol, position + 1, end)
        {
            return true;
        }
        return match_tokens(tokens, index + 1, symbol, position, end);
    }
    let mut longest = position;
    while longest < end && token_matches(&token, symbol[longest]) {
        longest += 1;
    }
    let minimum = if token.quantifier == '+' {
        position + 1
    } else {
        position
    };
    if longest < minimum {
        return false;
    }
    let mut q = longest;
    loop {
        if match_tokens(tokens, index + 1, symbol, q, end) {
            return true;
        }
        if q == minimum {
            break;
        }
        q -= 1;
    }
    false
}

fn match_groups(
    groups: &[Vec<PatternToken>],
    symbol: &[char],
    start: usize,
    group: usize,
    lengths: &mut Vec<usize>,
) -> bool {
    if group == groups.len() {
        return true;
    }
    let longest = symbol.len() - start;
    let mut length = longest;
    loop {
        if match_tokens(&groups[group], 0, symbol, start, start + length) {
            lengths.push(length);
            if match_groups(groups, symbol, start + length, group + 1, lengths) {
                return true;
            }
            lengths.pop();
        }
        if length == 0 {
            break;
        }
        length -= 1;
    }
    false
}

fn match_patterns(patterns: &[String], symbol: &[char]) -> Vec<usize> {
    let groups: Vec<Vec<PatternToken>> = patterns.iter().map(|p| compile_tokens(p)).collect();
    let mut lengths = Vec::new();
    if !match_groups(&groups, symbol, 0, 0, &mut lengths) {
        lengths.clear();
    }
    lengths
}

fn match_argument(parser_id: usize, action: &Action, symbol: &[char]) -> Result<usize, ArgError> {
    let lengths = match_patterns(&[nargs_pattern(action)], symbol);
    match lengths.first() {
        Some(value) => Ok(*value),
        None => Err(ArgError {
            parser: parser_id,
            action: argument_name(action),
            message: match action.nargs {
                NargsKind::None => "expected one argument",
                NargsKind::Zero => "expected 0 arguments",
                NargsKind::Optional => "expected at most one argument",
                NargsKind::OneOrMore => "expected at least one argument",
                NargsKind::ZeroOrMore => "expected 0 arguments",
                NargsKind::Remainder => "expected 0 arguments",
                NargsKind::Parser => "expected 1 argument",
            }
            .to_string(),
        }),
    }
}

// --- metavar and usage parts ------------------------------------------------

fn default_metavar(action: &Action) -> String {
    if !action.metavar.is_empty() {
        return action.metavar.clone();
    }
    if !action.choices.is_empty() {
        return format!("{{{}}}", join(&action.choices, ","));
    }
    if action.option_strings.is_empty() {
        return action.dest.clone();
    }
    action.dest.to_ascii_uppercase()
}

fn args_text(action: &Action) -> String {
    let metavar = default_metavar(action);
    match action.nargs {
        NargsKind::None => metavar,
        NargsKind::Zero => String::new(),
        NargsKind::Optional => format!("[{}]", metavar),
        NargsKind::ZeroOrMore => format!("[{} ...]", metavar),
        NargsKind::OneOrMore => format!("{} [{} ...]", metavar, metavar),
        NargsKind::Remainder => "...".to_string(),
        NargsKind::Parser => format!("{} ...", metavar),
    }
}

fn invocation_text(action: &Action) -> String {
    if action.option_strings.is_empty() {
        return default_metavar(action);
    }
    let joined = join(&action.option_strings, ", ");
    if action.nargs == NargsKind::Zero {
        return joined;
    }
    format!("{} {}", joined, args_text(action))
}

fn usage_part(action: &Action) -> String {
    if action.option_strings.is_empty() {
        return args_text(action);
    }
    let mut part = action.option_strings[0].clone();
    if action.nargs != NargsKind::Zero {
        part.push(' ');
        part.push_str(&args_text(action));
    }
    if !action.required {
        part = format!("[{}]", part);
    }
    part
}

// --- help rendering ---------------------------------------------------------

fn wrap_help(text: &str, width: usize) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_width: usize = 0;
    for word in words {
        let word_width = display_width(word);
        if !line.is_empty() && line_width + 1 + word_width > width {
            lines.push(std::mem::take(&mut line));
            line_width = 0;
        }
        if !line.is_empty() {
            line.push(' ');
            line_width += 1;
        }
        line.push_str(word);
        line_width += word_width;
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn format_action_line(
    invocation: &str,
    help: &str,
    indent: usize,
    action_max_length: usize,
) -> String {
    let help_position = (action_max_length + 2).min(MAX_HELP_POSITION);
    let help_width = HELP_WIDTH.saturating_sub(help_position).max(11);
    let action_width = help_position.saturating_sub(indent + 2);

    if help.is_empty() {
        return format!("{}{}\n", pad(indent), invocation);
    }

    let mut indent_first = 0;
    let mut body = String::new();
    let invocation_width = display_width(invocation);
    if invocation_width <= action_width {
        body.push_str(&pad(indent));
        body.push_str(invocation);
        body.push_str(&pad(action_width - invocation_width + 2));
    } else {
        body.push_str(&pad(indent));
        body.push_str(invocation);
        body.push('\n');
        indent_first = help_position;
    }

    let lines = wrap_help(help, help_width);
    if let Some(first) = lines.first() {
        body.push_str(&pad(indent_first));
        body.push_str(first);
        body.push('\n');
        for line in &lines[1..] {
            body.push_str(&pad(help_position));
            body.push_str(line);
            body.push('\n');
        }
    }
    body
}

fn format_section(heading: &str, actions: &[&Action], longest: usize) -> String {
    if actions.is_empty() {
        return String::new();
    }
    let mut body = String::new();
    for action in actions {
        body.push_str(&format_action_line(
            &invocation_text(action),
            &action.help,
            SECTION_INDENT,
            longest,
        ));
        for sub in &action.subcommands {
            body.push_str(&format_action_line(
                &sub.name,
                &sub.help,
                SECTION_INDENT * 2,
                longest,
            ));
        }
    }
    format!("\n{}:\n{}\n", heading, body)
}

fn get_lines(
    pieces: &[String],
    indent: &str,
    with_prefix: bool,
    first_line_only: bool,
) -> Vec<String> {
    const PREFIX: &str = "usage: ";
    const TEXT_WIDTH: usize = HELP_WIDTH;
    let mut lines: Vec<String> = Vec::new();
    let mut line: Vec<String> = Vec::new();
    let indent_length = indent.len();
    let mut line_len = if with_prefix {
        PREFIX.len() - 1
    } else {
        indent_length.saturating_sub(1)
    };
    for part in pieces {
        let part_len = display_width(part);
        if line_len + 1 + part_len > TEXT_WIDTH && !line.is_empty() {
            lines.push(format!("{}{}", indent, join(&line, " ")));
            line.clear();
            line_len = indent_length.saturating_sub(1);
        }
        line.push(part.clone());
        line_len += part_len + 1;
    }
    if !line.is_empty() {
        lines.push(format!("{}{}", indent, join(&line, " ")));
    }
    if with_prefix
        && first_line_only
        && let Some(first) = lines.first_mut()
        && first.len() >= indent_length
    {
        first.drain(..indent_length);
    }
    lines
}

fn format_usage(parser: &Parser) -> String {
    const PREFIX: &str = "usage: ";
    const TEXT_WIDTH: usize = HELP_WIDTH;

    let mut opt_parts: Vec<String> = Vec::new();
    let mut pos_parts: Vec<String> = Vec::new();
    for action in &parser.actions {
        if action.option_strings.is_empty() {
            pos_parts.push(usage_part(action));
        } else {
            opt_parts.push(usage_part(action));
        }
    }

    let mut flat = parser.prog.clone();
    for part in opt_parts.iter().chain(pos_parts.iter()) {
        flat.push(' ');
        flat.push_str(part);
    }
    if PREFIX.len() + display_width(&flat) <= TEXT_WIDTH {
        return format!("{}{}", PREFIX, flat);
    }

    let prog_len = display_width(&parser.prog);
    let mut lines: Vec<String>;
    if PREFIX.len() + prog_len <= TEXT_WIDTH * 3 / 4 {
        let indent = " ".repeat(PREFIX.len() + prog_len + 1);
        if !opt_parts.is_empty() {
            let mut head: Vec<String> = vec![parser.prog.clone()];
            head.extend(opt_parts.iter().cloned());
            lines = get_lines(&head, &indent, true, true);
            lines.extend(get_lines(&pos_parts, &indent, false, false));
        } else if !pos_parts.is_empty() {
            let mut head: Vec<String> = vec![parser.prog.clone()];
            head.extend(pos_parts.iter().cloned());
            lines = get_lines(&head, &indent, true, true);
        } else {
            lines = vec![parser.prog.clone()];
        }
    } else {
        let indent = " ".repeat(PREFIX.len());
        let mut parts = opt_parts.clone();
        parts.extend(pos_parts.iter().cloned());
        lines = get_lines(&parts, &indent, false, false);
        if lines.len() > 1 {
            lines = get_lines(&opt_parts, &indent, false, false);
            lines.extend(get_lines(&pos_parts, &indent, false, false));
        }
        lines.insert(0, parser.prog.clone());
    }

    let mut result = String::from(PREFIX);
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            result.push('\n');
        }
        result.push_str(line);
    }
    result
}

fn format_help(parser: &Parser) -> String {
    let positionals: Vec<&Action> = parser
        .actions
        .iter()
        .filter(|a| a.option_strings.is_empty())
        .collect();
    let optionals: Vec<&Action> = parser
        .actions
        .iter()
        .filter(|a| !a.option_strings.is_empty())
        .collect();

    let mut longest = 0;
    for action in &parser.actions {
        longest = longest.max(display_width(&invocation_text(action)) + SECTION_INDENT);
        for sub in &action.subcommands {
            longest = longest.max(display_width(&sub.name) + SECTION_INDENT * 2);
        }
    }

    let mut page = format_usage(parser);
    page.push_str("\n\n");
    if !parser.description.is_empty() {
        page.push_str(&parser.description);
        page.push_str("\n\n");
    }
    page.push_str(&format_section(
        "positional arguments",
        &positionals,
        longest,
    ));
    page.push_str(&format_section("options", &optionals, longest));

    let mut collapsed = String::with_capacity(page.len());
    let mut blank_run = 0;
    for ch in page.chars() {
        if ch == '\n' {
            blank_run += 1;
            if blank_run > 2 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        collapsed.push(ch);
    }
    let trimmed = collapsed.trim_matches('\n');
    trimmed.to_string()
}

fn print_help_and_exit(parser: &Parser) -> ! {
    print_out_raw(&(format_help(parser) + "\n"));
    std::process::exit(0);
}

fn fail_usage(reporter: &Reporter, parser_id: usize, message: &str) -> ! {
    let parser = reporter.parser(parser_id);
    print_err(&format_usage(parser));
    print_err(&format!("{}: error: {}", parser.prog, message));
    std::process::exit(EXIT_USAGE);
}

// --- option recognition -----------------------------------------------------

#[derive(Debug, Clone)]
struct OptionTuple {
    action: Option<Action>,
    option_string: String,
    separator: Option<String>,
    explicit_arg: Option<String>,
}

fn option_tuples(parser: &Parser, argument: &str) -> Vec<OptionTuple> {
    let chars: Vec<char> = argument.chars().collect();
    let mut result = Vec::new();
    let first = chars[0];
    if chars.len() >= 2 && chars[1] == first {
        let equal = argument.find('=');
        let mut prefix = argument.to_string();
        let mut separator = None;
        let mut explicit_arg = None;
        if let Some(index) = equal {
            prefix = argument[..index].to_string();
            separator = Some("=".to_string());
            explicit_arg = Some(argument[index + 1..].to_string());
        }
        for action in &parser.actions {
            for option in &action.option_strings {
                if option.starts_with(&prefix) {
                    result.push(OptionTuple {
                        action: Some(action.clone()),
                        option_string: option.clone(),
                        separator: separator.clone(),
                        explicit_arg: explicit_arg.clone(),
                    });
                }
            }
        }
    } else {
        let short_prefix: String = chars[..2.min(chars.len())].iter().collect();
        let short_explicit: String = chars[2.min(chars.len())..].iter().collect();
        for action in &parser.actions {
            for option in &action.option_strings {
                if *option == short_prefix {
                    result.push(OptionTuple {
                        action: Some(action.clone()),
                        option_string: option.clone(),
                        separator: Some(String::new()),
                        explicit_arg: Some(short_explicit.clone()),
                    });
                } else if option.starts_with(argument) {
                    result.push(OptionTuple {
                        action: Some(action.clone()),
                        option_string: option.clone(),
                        separator: None,
                        explicit_arg: None,
                    });
                }
            }
        }
    }
    result
}

fn is_negative_number(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 2 || chars[0] != '-' {
        return false;
    }
    let mut digits = true;
    let mut dot = false;
    for ch in &chars[1..] {
        if *ch == '.' && !dot {
            dot = true;
            continue;
        }
        if !ch.is_ascii_digit() {
            digits = false;
            break;
        }
    }
    digits
}

fn parse_optional(parser: &Parser, argument: &str) -> Option<Vec<OptionTuple>> {
    if argument.is_empty() || !argument.starts_with('-') {
        return None;
    }
    if let Some(action) = find_option(parser, argument) {
        return Some(vec![OptionTuple {
            action: Some(action.clone()),
            option_string: argument.to_string(),
            separator: None,
            explicit_arg: None,
        }]);
    }
    if argument.chars().count() == 1 {
        return None;
    }
    if let Some(equal) = argument.find('=') {
        let head = &argument[..equal];
        if let Some(action) = find_option(parser, head) {
            return Some(vec![OptionTuple {
                action: Some(action.clone()),
                option_string: head.to_string(),
                separator: Some("=".to_string()),
                explicit_arg: Some(argument[equal + 1..].to_string()),
            }]);
        }
    }
    let tuples = option_tuples(parser, argument);
    if !tuples.is_empty() {
        return Some(tuples);
    }
    if is_negative_number(argument) || argument.contains(' ') {
        return None;
    }
    Some(vec![OptionTuple {
        action: None,
        option_string: argument.to_string(),
        separator: None,
        explicit_arg: None,
    }])
}

// --- parse loop -------------------------------------------------------------

#[derive(Debug, Default)]
struct ParseState {
    values: BTreeMap<String, Vec<String>>,
    extras: Vec<String>,
    seen: Vec<String>,
}

impl ParseState {
    fn take_action(
        &mut self,
        reporter: &Reporter,
        parser_id: usize,
        action: &Action,
        mut values: Vec<String>,
    ) -> Result<(), ArgError> {
        if !self.seen.contains(&action.dest) {
            self.seen.push(action.dest.clone());
        }
        if action.kind == ActionKind::Help {
            print_help_and_exit(reporter.parser(parser_id));
        }

        if action.kind == ActionKind::Subparsers {
            let parser_name = values.first().cloned().unwrap_or_default();
            if !action.choices.contains(&parser_name) {
                let choices = action
                    .choices
                    .iter()
                    .map(|name| repr(name))
                    .collect::<Vec<String>>()
                    .join(", ");
                return Err(ArgError {
                    parser: parser_id,
                    action: argument_name(action),
                    message: format!(
                        "invalid choice: {} (choose from {})",
                        repr(&parser_name),
                        choices
                    ),
                });
            }
            self.values
                .insert(action.dest.clone(), vec![parser_name.clone()]);
            let sub = action
                .subcommands
                .iter()
                .find(|command| command.name == parser_name)
                .map(|command| command.parser);
            let sub = match sub {
                Some(id) => id,
                None => {
                    return Err(ArgError {
                        parser: parser_id,
                        action: argument_name(action),
                        message: format!("unknown parser {}", repr(&parser_name)),
                    });
                }
            };
            let rest: Vec<String> = values.split_off(1.min(values.len()));
            let outcome = parse_known_args(reporter, sub, &rest)?;
            for (key, value) in outcome.values {
                self.values.insert(key, value);
            }
            self.extras.extend(outcome.extras);
            return Ok(());
        }

        // ArgumentParser._get_values: drop the first "--" marker.
        if action.nargs != NargsKind::Remainder
            && action.nargs != NargsKind::Parser
            && let Some(index) = values.iter().position(|value| value == "--")
        {
            values.remove(index);
        }

        match action.kind {
            ActionKind::Append => {
                self.values
                    .entry(action.dest.clone())
                    .or_default()
                    .extend(values);
            }
            _ => {
                self.values.insert(action.dest.clone(), values);
            }
        }
        Ok(())
    }
}

fn parse_known_args(
    reporter: &Reporter,
    parser_id: usize,
    arguments: &[String],
) -> Result<ParseState, ArgError> {
    let parser = reporter.parser(parser_id);
    let mut state = ParseState::default();

    let mut pattern: Vec<char> = vec!['A'; arguments.len()];
    let mut option_indices: BTreeMap<usize, Vec<OptionTuple>> = BTreeMap::new();
    for i in 0..arguments.len() {
        if arguments[i] == "--" {
            pattern[i] = '-';
            for slot in pattern.iter_mut().skip(i + 1) {
                *slot = 'A';
            }
            break;
        }
        if let Some(tuples) = parse_optional(parser, &arguments[i]) {
            option_indices.insert(i, tuples);
            pattern[i] = 'O';
        }
    }
    let symbol: Vec<char> = pattern.clone();

    let mut positionals: Vec<Action> = parser
        .actions
        .iter()
        .filter(|a| a.option_strings.is_empty())
        .cloned()
        .collect();

    let consume_positionals = |state: &mut ParseState,
                               positionals: &mut Vec<Action>,
                               start: usize|
     -> Result<usize, ArgError> {
        let mut counts: Vec<usize> = Vec::new();
        let mut consumed = 0;
        let mut count = positionals.len();
        while count > 0 {
            let patterns: Vec<String> = positionals.iter().take(count).map(nargs_pattern).collect();
            let slice = &symbol[start.min(symbol.len())..];
            let lengths = match_patterns(&patterns, slice);
            if !lengths.is_empty() {
                counts = lengths;
                consumed = count;
                break;
            }
            count -= 1;
        }

        let mut index = start;
        for i in 0..counts.len() {
            let mut values: Vec<String> = Vec::new();
            for k in 0..counts[i] {
                if index + k < arguments.len() {
                    values.push(arguments[index + k].clone());
                }
            }
            let kind = positionals[i].nargs;
            if kind == NargsKind::Parser {
                if index < pattern.len()
                    && pattern[index] == '-'
                    && let Some(position) = values.iter().position(|value| value == "--")
                {
                    values.remove(position);
                }
            } else if kind != NargsKind::Remainder
                && let Some(position) = values.iter().position(|value| value == "--")
            {
                values.remove(position);
            }
            index += counts[i];
            let action = positionals[i].clone();
            state.take_action(reporter, parser_id, &action, values)?;
        }
        positionals.drain(..consumed.min(positionals.len()));
        Ok(index)
    };

    let consume_optional = |state: &mut ParseState, start: usize| -> Result<usize, ArgError> {
        let tuples = match option_indices.get(&start) {
            Some(tuples) => tuples.clone(),
            None => return Ok(start + 1),
        };
        if tuples.len() > 1 {
            let matches: Vec<String> = tuples
                .iter()
                .map(|tuple| tuple.option_string.clone())
                .collect();
            return Err(ArgError {
                parser: parser_id,
                action: String::new(),
                message: format!(
                    "ambiguous option: {} could match {}",
                    arguments[start],
                    join(&matches, ", ")
                ),
            });
        }

        let first_tuple = &tuples[0];
        let mut action = match &first_tuple.action {
            Some(action) => action.clone(),
            None => {
                state.extras.push(arguments[start].clone());
                return Ok(start + 1);
            }
        };
        let mut option_string = first_tuple.option_string.clone();
        let mut explicit_arg = first_tuple.explicit_arg.clone();
        let mut separator = first_tuple.separator.clone();
        let stop;

        let mut action_tuples: Vec<(Action, Vec<String>)> = Vec::new();
        loop {
            if let Some(explicit) = explicit_arg.clone() {
                let arg_count = match_argument(parser_id, &action, &['A'])?;
                if arg_count == 0
                    && option_string.chars().count() > 1
                    && option_string.chars().nth(1) != Some('-')
                    && !explicit.is_empty()
                {
                    let has_separator =
                        separator.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
                    let first_char = explicit.chars().next().unwrap_or('\0');
                    if has_separator || first_char == '-' || first_char == '/' {
                        return Err(ArgError {
                            parser: parser_id,
                            action: argument_name(&action),
                            message: format!("ignored explicit argument {}", repr(&explicit)),
                        });
                    }
                    action_tuples.push((action.clone(), Vec::new()));
                    let prefix_char = option_string.chars().next().unwrap_or('\0');
                    let next_option: String = format!("{}{}", prefix_char, first_char);
                    match find_option(reporter.parser(parser_id), &next_option) {
                        Some(next) => {
                            let rest: String = explicit.chars().skip(1).collect();
                            action = next.clone();
                            option_string = next_option;
                            if rest.is_empty() {
                                separator = None;
                                explicit_arg = None;
                            } else if rest.starts_with('=') {
                                separator = Some("=".to_string());
                                explicit_arg = Some(rest.chars().skip(1).collect());
                            } else {
                                separator = Some(String::new());
                                explicit_arg = Some(rest);
                            }
                            continue;
                        }
                        None => {
                            state.extras.push(format!("{}{}", prefix_char, explicit));
                            stop = start + 1;
                            break;
                        }
                    }
                }
                if arg_count == 1 {
                    stop = start + 1;
                    action_tuples.push((action.clone(), vec![explicit]));
                    break;
                }
                return Err(ArgError {
                    parser: parser_id,
                    action: argument_name(&action),
                    message: format!("ignored explicit argument {}", repr(&explicit)),
                });
            }

            let first = start + 1;
            let slice: Vec<char> = symbol[first.min(symbol.len())..].to_vec();
            let arg_count = match_argument(parser_id, &action, &slice)?;
            stop = first + arg_count;
            let mut values: Vec<String> = Vec::new();
            for i in first..stop {
                if i < arguments.len() {
                    values.push(arguments[i].clone());
                }
            }
            action_tuples.push((action.clone(), values));
            break;
        }

        for (target, values) in action_tuples {
            state.take_action(reporter, parser_id, &target, values)?;
        }
        Ok(stop)
    };

    let mut start_index = 0usize;
    let max_option_index = option_indices.keys().next_back().copied();

    while let Some(max_index) = max_option_index {
        if start_index > max_index {
            break;
        }
        let mut next_option = max_index;
        for index in option_indices.keys() {
            if *index >= start_index {
                next_option = *index;
                break;
            }
        }
        if start_index != next_option {
            let positionals_end = consume_positionals(&mut state, &mut positionals, start_index)?;
            if positionals_end > start_index {
                start_index = positionals_end;
                continue;
            }
            start_index = positionals_end;
        }
        if !option_indices.contains_key(&start_index) {
            for i in start_index..next_option {
                if i < arguments.len() {
                    state.extras.push(arguments[i].clone());
                }
            }
            start_index = next_option;
        }
        start_index = consume_optional(&mut state, start_index)?;
    }

    let stop_index = consume_positionals(&mut state, &mut positionals, start_index)?;
    for argument in &arguments[stop_index.min(arguments.len())..] {
        state.extras.push(argument.clone());
    }

    let mut missing: Vec<String> = Vec::new();
    for action in &parser.actions {
        if action.required && !state.seen.contains(&action.dest) {
            missing.push(argument_name(action));
        }
    }
    if !missing.is_empty() {
        return Err(ArgError {
            parser: parser_id,
            action: String::new(),
            message: format!(
                "the following arguments are required: {}",
                join(&missing, ", ")
            ),
        });
    }

    Ok(state)
}

// --- the CLI's own parser ---------------------------------------------------

fn program_name(arguments: &[String]) -> String {
    let mut name = arguments
        .first()
        .cloned()
        .unwrap_or_else(|| "IdentityV_Replay_Parser_CLI".to_string());
    if let Some(slash) = name.rfind(['\\', '/']) {
        name = name[slash + 1..].to_string();
    }
    if name.len() > 4 && (name.ends_with(".exe") || name.ends_with(".EXE")) {
        name.truncate(name.len() - 4);
    }
    if name.is_empty() {
        name = "IdentityV_Replay_Parser_CLI".to_string();
    }
    name
}

fn help_action() -> Action {
    let mut action = Action::new("help");
    action.option_strings = vec!["-h".to_string(), "--help".to_string()];
    action.nargs = NargsKind::Zero;
    action.kind = ActionKind::Help;
    action.help = "show this help message and exit".to_string();
    action
}

fn store_action(dest: &str, options: &[&str], help: &str) -> Action {
    let mut action = Action::new(dest);
    action.option_strings = options.iter().map(|o| o.to_string()).collect();
    action.kind = ActionKind::Store;
    action.help = help.to_string();
    action
}

fn typed_store_action(dest: &str, options: &[&str], metavar: &str, help: &str) -> Action {
    let mut action = store_action(dest, options, help);
    action.metavar = metavar.to_string();
    action
}

fn flag_action(dest: &str, options: &[&str], help: &str) -> Action {
    let mut action = store_action(dest, options, help);
    action.nargs = NargsKind::Zero;
    action.kind = ActionKind::StoreTrue;
    action
}

fn positional(dest: &str, help: &str) -> Action {
    let mut action = Action::new(dest);
    action.nargs = NargsKind::None;
    action.help = help.to_string();
    action.required = true;
    action
}

#[derive(Debug, Default)]
struct Options {
    verbose: bool,
    command: String,
    root_dir: PathBuf,
    export_csv: Option<PathBuf>,
    export_json: Option<PathBuf>,
    filters: Vec<String>,
    show_errors: bool,
    output_dir: PathBuf,
    hash: Option<String>,
    force: bool,
    compression_level: u32,
    zip_file: PathBuf,
}

fn build_parsers(root_prog: &str) -> Reporter {
    let mut parsers: Vec<Parser> = vec![
        Parser {
            prog: root_prog.to_string(),
            description: String::new(),
            actions: Vec::new(),
        },
        Parser {
            prog: format!("{} parse", root_prog),
            description: String::new(),
            actions: Vec::new(),
        },
        Parser {
            prog: format!("{} export", root_prog),
            description: String::new(),
            actions: Vec::new(),
        },
        Parser {
            prog: format!("{} import", root_prog),
            description: String::new(),
            actions: Vec::new(),
        },
    ];
    let root = 0usize;
    let parse_id = 1usize;
    let export_id = 2usize;
    let import_id = 3usize;

    parsers[root].description =
        "Identity V Replay CLI Tool - Parse, export, and import replay files.".to_string();
    parsers[root].actions.push(help_action());
    parsers[root].actions.push(flag_action(
        "verbose",
        &["-v", "--verbose"],
        "Enable verbose logging",
    ));
    {
        let mut subparsers = Action::new("command");
        subparsers.nargs = NargsKind::Parser;
        subparsers.kind = ActionKind::Subparsers;
        subparsers.help = "Subcommands".to_string();
        subparsers.required = true;
        subparsers.choices = vec![
            "parse".to_string(),
            "export".to_string(),
            "import".to_string(),
        ];
        subparsers.subcommands = vec![
            SubCommand {
                name: "parse".to_string(),
                help: "Parse replay directory and display/export info".to_string(),
                parser: parse_id,
            },
            SubCommand {
                name: "export".to_string(),
                help: "Export replay(s) as ZIP".to_string(),
                parser: export_id,
            },
            SubCommand {
                name: "import".to_string(),
                help: "Import a ZIP file into replay directory".to_string(),
                parser: import_id,
            },
        ];
        parsers[root].actions.push(subparsers);
    }

    parsers[parse_id].actions.push(help_action());
    parsers[parse_id].actions.push(positional(
        "root_dir",
        "Root directory containing replay folders",
    ));
    parsers[parse_id].actions.push(store_action(
        "export_csv",
        &["--export-csv"],
        "Export statistics to CSV file",
    ));
    parsers[parse_id].actions.push(store_action(
        "export_json",
        &["--export-json"],
        "Export statistics to JSON file",
    ));
    {
        let mut filter = store_action(
            "filter",
            &["--filter"],
            "Filter results (e.g., --filter result=0跑 --filter map=军工厂)",
        );
        filter.kind = ActionKind::Append;
        parsers[parse_id].actions.push(filter);
    }
    parsers[parse_id].actions.push(flag_action(
        "show_errors",
        &["--show-errors"],
        "Show parsing errors in output",
    ));

    parsers[export_id].actions.push(help_action());
    parsers[export_id].actions.push(positional(
        "root_dir",
        "Root directory containing replay folders",
    ));
    parsers[export_id].actions.push(store_action(
        "output_dir",
        &["--output-dir", "-o"],
        "Output directory for ZIP files (default: current directory)",
    ));
    {
        let mut filter = store_action("filter", &["--filter"], "Filter which replays to export");
        filter.kind = ActionKind::Append;
        parsers[export_id].actions.push(filter);
    }
    parsers[export_id].actions.push(store_action(
        "hash",
        &["--hash"],
        "Export a single replay by folder hash (overrides filter)",
    ));
    parsers[export_id].actions.push(typed_store_action(
        "compression_level",
        &["--compression-level"],
        "{0..9}",
        "ZIP compression level 0-9 (default: 6)",
    ));
    parsers[export_id].actions.push(flag_action(
        "force",
        &["--force", "-f"],
        "Overwrite existing ZIP files without asking",
    ));

    parsers[import_id].actions.push(help_action());
    parsers[import_id]
        .actions
        .push(positional("root_dir", "Replay root directory"));
    parsers[import_id]
        .actions
        .push(positional("zip_file", "ZIP file to import"));
    parsers[import_id].actions.push(flag_action(
        "force",
        &["--force", "-f"],
        "Overwrite existing folder if present",
    ));

    Reporter { parsers, root }
}

fn parse_arguments(arguments: &[String]) -> Options {
    let root_prog = program_name(arguments);
    let reporter = build_parsers(&root_prog);
    let args: Vec<String> = if arguments.is_empty() {
        Vec::new()
    } else {
        arguments[1..].to_vec()
    };

    let outcome = match parse_known_args(&reporter, reporter.root, &args) {
        Ok(state) => state,
        Err(error) => fail_usage(&reporter, error.parser, &error.render()),
    };

    if !outcome.extras.is_empty() {
        fail_usage(
            &reporter,
            reporter.root,
            &format!("unrecognized arguments: {}", join(&outcome.extras, " ")),
        );
    }

    let has = |dest: &str| outcome.values.contains_key(dest);
    let first = |dest: &str| -> String {
        outcome
            .values
            .get(dest)
            .and_then(|values| values.first())
            .cloned()
            .unwrap_or_default()
    };

    let mut options = Options {
        verbose: has("verbose"),
        command: first("command"),
        compression_level: DEFAULT_LEVEL,
        ..Options::default()
    };

    if options.command == "parse" {
        options.root_dir = path_from_utf8(&first("root_dir"));
        if has("export_csv") {
            options.export_csv = Some(path_from_utf8(&first("export_csv")));
        }
        if has("export_json") {
            options.export_json = Some(path_from_utf8(&first("export_json")));
        }
        if has("filter") {
            options.filters = outcome.values.get("filter").cloned().unwrap_or_default();
        }
        options.show_errors = has("show_errors");
    } else if options.command == "export" {
        options.output_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        options.root_dir = path_from_utf8(&first("root_dir"));
        if has("output_dir") {
            options.output_dir = path_from_utf8(&first("output_dir"));
        }
        if has("filter") {
            options.filters = outcome.values.get("filter").cloned().unwrap_or_default();
        }
        if has("hash") {
            options.hash = Some(first("hash"));
        }
        if has("compression_level") {
            options.compression_level = parse_compression_level(&first("compression_level"));
        }
        options.force = has("force");
    } else {
        options.root_dir = path_from_utf8(&first("root_dir"));
        options.zip_file = path_from_utf8(&first("zip_file"));
        options.force = has("force");
    }
    options
}

fn parse_compression_level(text: &str) -> u32 {
    match text.parse::<u32>() {
        Ok(level) if (MIN_LEVEL..=MAX_LEVEL).contains(&level) => level,
        _ => u32::MAX,
    }
}

fn setup_logging(verbose: bool) {
    set_log_level(if verbose {
        LogLevel::Debug
    } else {
        LogLevel::Info
    });
}

fn print_replays(replays: &[ReplayInfo], show_all: bool) {
    for info in replays {
        if info.display_line.starts_with("ERROR:") && !show_all {
            continue;
        }
        print_out(&format!("{} -> {}", info.folder_name, info.display_line));
    }
}

fn collect_filters(texts: &[String]) -> Vec<ReplayFilter> {
    let mut filters = Vec::new();
    for text in texts {
        match parse_filter(text) {
            Ok(filter) => filters.push(filter),
            Err(error) => log_warning(&error.message),
        }
    }
    filters
}

/// Reports whether `path` is an existing directory, printing the CLI error
/// message when it is not.
fn require_directory(path: &Path) -> bool {
    if path.is_dir() {
        return true;
    }
    print_err(&format!("Error: {} is not a directory", path_to_utf8(path)));
    false
}

fn run_parse(options: &Options) -> i32 {
    if !require_directory(&options.root_dir) {
        return 1;
    }

    let mut replays = parse_all_replays(&options.root_dir);
    if !options.filters.is_empty() {
        replays = filter_replays(&replays, &collect_filters(&options.filters));
    }

    print_replays(&replays, options.show_errors);

    if let Some(path) = &options.export_csv {
        if let Err(error) = export_statistics(&replays, path, StatisticsFormat::Csv) {
            print_err(&error);
            return 1;
        }
        print_out(&format!("Statistics exported to {}", path_to_utf8(path)));
    }
    if let Some(path) = &options.export_json {
        if let Err(error) = export_statistics(&replays, path, StatisticsFormat::Json) {
            print_err(&error);
            return 1;
        }
        print_out(&format!("Statistics exported to {}", path_to_utf8(path)));
    }
    0
}

fn run_export(options: &Options) -> i32 {
    if !(MIN_LEVEL..=MAX_LEVEL).contains(&options.compression_level) {
        print_err(&format!(
            "Error: --compression-level must be an integer from {MIN_LEVEL} to {MAX_LEVEL}"
        ));
        return 2;
    }
    if !require_directory(&options.root_dir) {
        return 1;
    }
    let _ = std::fs::create_dir_all(&options.output_dir);

    let all_replays = parse_all_replays(&options.root_dir);
    let valid: Vec<ReplayInfo> = all_replays
        .into_iter()
        .filter(|info| !info.display_line.starts_with("ERROR:"))
        .collect();

    if let Some(hash) = &options.hash {
        let target = match valid.iter().find(|info| info.folder_name == *hash) {
            Some(target) => target,
            None => {
                print_err(&format!(
                    "Error: Replay with hash {} not found or failed parsing",
                    hash
                ));
                return 1;
            }
        };
        return match export_replay_as_zip(
            target,
            &options.root_dir,
            &options.output_dir,
            options.force,
            options.compression_level,
        ) {
            Ok(zip_path) => {
                print_out(&format!("Exported: {}", path_to_utf8(&zip_path)));
                0
            }
            Err(error) => {
                print_err(&format!("Export failed: {}", error));
                1
            }
        };
    }

    let replays_to_export = if options.filters.is_empty() {
        valid
    } else {
        filter_replays(&valid, &collect_filters(&options.filters))
    };

    if replays_to_export.is_empty() {
        print_err("No replays match the criteria.");
        return 0;
    }

    // Every file of every replay goes into one compression job list; archives
    // are then assembled and written in directory order.
    let outcomes: Vec<(String, Result<PathBuf, String>)> = replays_to_export
        .iter()
        .map(|replay| replay.folder_name.clone())
        .zip(export_replays_as_zips(
            &replays_to_export,
            &options.root_dir,
            &options.output_dir,
            options.force,
            options.compression_level,
        ))
        .collect();

    let mut exported = 0;
    let mut failed = 0;
    for (folder_name, outcome) in outcomes {
        match outcome {
            Ok(zip_path) => {
                print_out(&format!("Exported: {}", path_to_utf8(&zip_path)));
                exported += 1;
            }
            Err(message) => {
                if message.starts_with("ZIP file already exists:") {
                    print_out(&format!("Skipping {}: {}", folder_name, message));
                } else {
                    print_err(&format!("Failed to export {}: {}", folder_name, message));
                }
                failed += 1;
            }
        }
    }
    print_out(&format!(
        "Export completed: {} succeeded, {} failed.",
        exported, failed
    ));
    0
}

fn run_import(options: &Options) -> i32 {
    if !require_directory(&options.root_dir) {
        return 1;
    }
    if !options.zip_file.is_file() {
        print_err(&format!(
            "Error: {} is not a file",
            path_to_utf8(&options.zip_file)
        ));
        return 1;
    }

    match import_zip(&options.zip_file, &options.root_dir, options.force) {
        Ok(hash) => {
            let name = options
                .zip_file
                .file_name()
                .map(|name| path_to_utf8(Path::new(name)))
                .unwrap_or_default();
            print_out(&format!(
                "Successfully imported {} as folder {}",
                name, hash
            ));
            0
        }
        Err(error) => {
            print_err(&format!("Import failed: {}", error));
            1
        }
    }
}

/// Entry point: the process arguments without the program name.
pub fn run(arguments: &[String]) -> i32 {
    let options = parse_arguments(arguments);
    setup_logging(options.verbose);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if options.command == "parse" {
            return run_parse(&options);
        }
        if options.command == "export" {
            return run_export(&options);
        }
        run_import(&options)
    }));

    result.unwrap_or_else(|_| {
        let message = "unexpected panic".to_string();
        log_error(&format!("Unhandled exception\n{}", message));
        print_err(&format!("Fatal error: {}", message));
        1
    })
}

/// Read the process arguments the way the original does on Windows.
pub fn process_arguments() -> Vec<String> {
    std::env::args_os()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_name_strips_the_exe_suffix() {
        assert_eq!(
            program_name(&["C:\\tools\\IdentityV_Replay_Parser_CLI.exe".to_string()]),
            "IdentityV_Replay_Parser_CLI"
        );
        assert_eq!(program_name(&[]), "IdentityV_Replay_Parser_CLI");
    }

    #[test]
    fn usage_of_the_root_parser_wraps_into_two_lines() {
        let reporter = build_parsers("IdentityV_Replay_Parser_CLI");
        let usage = format_usage(reporter.parser(reporter.root));
        assert!(usage.starts_with("usage: IdentityV_Replay_Parser_CLI"));
        for line in usage.lines() {
            assert!(display_width(line) <= HELP_WIDTH, "{}", line);
        }
    }

    #[test]
    fn help_lists_both_sections() {
        let reporter = build_parsers("idv");
        let help = format_help(reporter.parser(reporter.root));
        assert!(help.contains("positional arguments:"));
        assert!(help.contains("options:"));
        assert!(help.contains("show this help message and exit"));
    }

    #[test]
    fn option_tuples_expand_abbreviations() {
        let reporter = build_parsers("idv");
        let tuples = option_tuples(reporter.parser(1), "--export");
        assert_eq!(tuples.len(), 2);
        assert!(tuples.iter().all(|tuple| tuple.action.is_some()));
    }
}
