//! `s2-kit` — validate S2 messages and transcripts from the command line.
//!
//! Reads a file of S2 JSON, or a `.s2log` transcript, and reports every rule that fires
//! with its stable identifier.
//!
//! ```text
//! s2-kit validate message.json   # one message, or an array, or one per line
//! s2-kit validate --beta m.json   # read it as S2 JSON v0.0.2-beta
//! s2-kit replay session.s2log    # a whole conversation, cross-message rules and all
//! s2-kit rules                   # the catalogue, as Markdown
//! ```
//!
//! `validate` judges each message on its own. `replay` also asks:
//!
//! * is each message legal given everything before it;
//! * did the peer answer as this crate would, and if not, which rule explains it;
//! * was every message answered at all (`[s2-json #22]`).

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use s2_kit::codec::{DecodeOptions, decode_with};
use s2_kit::session::Analyzer;
use s2_kit::testing::{read_s2log, replay_with};
use s2_kit::types::WireProfile;
use s2_kit::validate::{Context, Severity, Validate, rules};
use serde_json::Value;

#[derive(Parser)]
#[command(
    name = "s2-kit",
    version,
    about = "Validate S2 messages and transcripts"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate a JSON message, a file of them, or one per line.
    ///
    /// Each message is judged on its own. For a recorded conversation use `replay`, which
    /// also runs the rules that need to know what came before.
    Validate {
        /// The file to read. `-` reads standard input.
        path: PathBuf,
        /// Strip properties the schema does not define instead of refusing the message.
        #[arg(long)]
        lenient: bool,
        /// Treat warnings as failures.
        #[arg(long)]
        strict_warnings: bool,
        /// Read the messages as S2 JSON v0.0.2-beta rather than v1.0.0.
        ///
        /// The two tags differ in one field, and reading a beta
        /// `DDBC.SystemDescription` as v1.0.0 refuses it for carrying
        /// `present_demand_rate` — which that tag requires.
        #[arg(long)]
        beta: bool,
    },
    /// Replay a `.s2log` transcript: cross-message rules, the answers, and the gaps.
    Replay {
        /// The transcript to read. `-` reads standard input.
        path: PathBuf,
        #[command(flatten)]
        options: ReplayOptions,
    },
    /// Print the rule catalogue as Markdown.
    Rules,
}

/// How to read a transcript. A struct rather than four `bool` arguments, because
/// `replay(text, true, false, false, true)` is a call nobody can check by reading.
#[derive(Debug, Clone, Copy, clap::Args)]
struct ReplayOptions {
    /// Refuse a message with a property the schema does not define.
    #[arg(long)]
    strict: bool,
    /// Treat warnings as failures.
    #[arg(long)]
    strict_warnings: bool,
    /// Read the transcript as S2 JSON v0.0.2-beta rather than v1.0.0.
    #[arg(long)]
    beta: bool,
    /// The transcript was carried by S2 Connect, where a handshake is redundant.
    #[arg(long)]
    s2_connect: bool,
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("s2-kit: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn read(path: &PathBuf) -> Result<String> {
    if path.as_os_str() == "-" {
        Ok(std::io::read_to_string(std::io::stdin())?)
    } else {
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
    }
}

fn run() -> Result<bool> {
    let cli = Cli::parse();
    match cli.command {
        Command::Rules => {
            print!("{}", s2_kit::validate::rules_markdown());
            Ok(true)
        }
        Command::Validate {
            path,
            lenient,
            strict_warnings,
            beta,
        } => Ok(validate_text(
            &read(&path)?,
            lenient,
            strict_warnings,
            profile(beta),
        )),
        Command::Replay { path, options } => Ok(replay_text(&read(&path)?, options)),
    }
}

/// Accepts a single message, a JSON array of them, or one message per line.
fn validate_text(text: &str, lenient: bool, strict_warnings: bool, profile: WireProfile) -> bool {
    let mut options = DecodeOptions::default().profile(profile);
    if lenient {
        options = options.lenient();
    }
    // The profile is a *validation* input as well as a decoding one: `S2-MSG-008` checks
    // the one field the two tags disagree about.
    let ctx = Context {
        profile,
        ..Context::empty()
    };

    let mut ok = true;
    let mut checked = 0usize;
    for (line_number, chunk) in messages_in(text).into_iter().enumerate() {
        checked += 1;
        let label = format!("message {}", line_number + 1);
        match decode_with(&chunk, &options) {
            Err(error) => {
                println!("{label}: {error}");
                ok = false;
            }
            Ok(decoded) => {
                let mut report = decoded.warnings();
                report.extend(decoded.message.validate(&ctx));
                for violation in report.violations() {
                    println!("{label}: {violation}");
                    if violation.severity == Severity::Error || strict_warnings {
                        ok = false;
                    }
                }
            }
        }
    }
    println!(
        "{checked} message(s) checked against {} rules: {}",
        rules::RULES.len(),
        if ok { "ok" } else { "FAILED" }
    );
    ok
}

/// Replays a recorded conversation on its own clock and prints what it found.
fn replay_text(text: &str, options: ReplayOptions) -> bool {
    let entries = read_s2log(text);
    if entries.is_empty() {
        eprintln!("s2-kit: no transcript lines found; expected JSON Lines of {{t, dir, msg}}");
        return false;
    }

    let mut analyzer = Analyzer::new().profile(profile(options.beta));
    if options.strict {
        analyzer = analyzer.strict();
    }
    if options.s2_connect {
        analyzer = analyzer.over_s2_connect();
    }

    let report = replay_with(&entries, analyzer);
    for finding in &report.findings {
        println!("{finding}");
    }
    let failed = report
        .findings
        .iter()
        .any(|finding| finding.is_error() || options.strict_warnings);
    println!(
        "{} line(s), {} answered, checked against {} rules: {}",
        report.lines,
        report.answered,
        rules::RULES.len(),
        if failed { "FAILED" } else { "ok" }
    );
    !failed
}

/// Which set of schemas to read against.
const fn profile(beta: bool) -> WireProfile {
    if beta {
        WireProfile::V0_0_2Beta
    } else {
        WireProfile::V1_0_0
    }
}

/// Splits the input into messages: one document, the elements of a JSON array, or one
/// record per line. A record of a transcript stands for the message in its `msg`.
///
/// A record that is not JSON is passed on as it is, so that it is reported by itself.
fn messages_in(text: &str) -> Vec<String> {
    let message = |record: &Value| record.get("msg").unwrap_or(record).to_string();
    match serde_json::from_str(text) {
        Ok(Value::Array(records)) => return records.iter().map(message).collect(),
        Ok(record) if record.get("msg").is_some() => return vec![message(&record)],
        Ok(_) => return vec![text.to_owned()],
        Err(_) => {}
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    // Printed over several lines, a document opens with a bare bracket. A broken one is
    // one mistake, not one per line.
    if lines.first().is_none_or(|line| line.len() == 1) {
        return vec![text.to_owned()];
    }
    lines
        .iter()
        .map(|line| match serde_json::from_str::<Value>(line) {
            Ok(record) if record.get("msg").is_some() => message(&record),
            _ => (*line).to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_bad_line_does_not_spoil_the_others() {
        let text = "{\"a\":1}\n{ broken\n\n{\"b\":2}\n";
        assert_eq!(messages_in(text), ["{\"a\":1}", "{ broken", "{\"b\":2}"]);
    }

    #[test]
    fn a_transcript_record_is_unwrapped_however_it_is_stored() {
        let record = "{\"t\":\"x\",\"dir\":\"in\",\"msg\":{\"a\":1}}";
        assert_eq!(messages_in(record), ["{\"a\":1}"]);
        assert_eq!(messages_in(&format!("[{record}]")), ["{\"a\":1}"]);
        assert_eq!(messages_in(&format!("{record}\n{record}")).len(), 2);
    }

    #[test]
    fn a_message_printed_over_several_lines_is_one_message() {
        assert_eq!(messages_in("{\n  \"a\": 1\n}\n").len(), 1);
        // Broken as well: one complaint, not one per line.
        assert_eq!(messages_in("{\n  \"a\": 1,\n}\n").len(), 1);
    }
}
