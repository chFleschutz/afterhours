//! Reads session transcripts (`claude`'s stream-json lines) into entries a person can follow:
//! what the session said, each tool call with its main argument, the first line of each
//! output and the final message.
//!
//! [`entries`] is the pure rule; [`read_page`] reads a part of a file, so a window that follows
//! a running session asks only for what was written since.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::model::{Step, TranscriptEntry, TranscriptKind, TranscriptPage};

/// The most entries one page holds; older ones are left out.
pub const MAX_ENTRIES: usize = 400;

/// The `type` of a line afterhours writes itself: the owner's words to the session, and what
/// went wrong around it.
pub const OWNER: &str = "afterhours_owner";
pub const NOTE: &str = "afterhours_note";

/// The file with the output of the worktree's setup, beside the issue's transcripts.
pub const SETUP: &str = "setup.log";

/// How a transcript's name spells the step.
pub fn step_name(step: Step) -> &'static str {
    match step {
        Step::Implement => "implement",
        Step::Review => "review",
        Step::Ci => "ci",
        Step::Finish => "finish",
        Step::Gate => "gate",
    }
}

/// The name of the transcript of a step's session, such as `implement-1.jsonl`.
pub fn name(step: Step, attempt: u32) -> String {
    format!("{}-{attempt}.jsonl", step_name(step))
}

/// The name of the file with the output of the gate command, such as `gate-1.log`. The session
/// that fixes what it found has the [`name`] of the same attempt.
pub fn gate_log(attempt: u32) -> String {
    format!("{}-{attempt}.log", step_name(Step::Gate))
}

/// Whether `file` is what a command wrote, not a session.
pub fn is_log(file: &str) -> bool {
    file.ends_with(".log")
}

/// Whether `file` is a name afterhours gives: [`SETUP`], a [`gate_log`] or one of [`name`]'s. Only
/// such files are read for the window, so nothing else on the PC can be.
pub fn is_name(file: &str) -> bool {
    if file == SETUP {
        return true;
    }
    let (stem, steps): (_, &[&str]) = match file.strip_suffix(".log") {
        Some(stem) => (Some(stem), &["gate"]),
        None => (
            file.strip_suffix(".jsonl"),
            &["implement", "review", "ci", "finish", "gate"],
        ),
    };
    let Some((step, attempt)) = stem.and_then(|stem| stem.rsplit_once('-')) else {
        return false;
    };
    steps.contains(&step) && !attempt.is_empty() && attempt.chars().all(|c| c.is_ascii_digit())
}

/// Where the issue's file `name` is: `<data_dir>/transcripts/<issue>/<name>`.
pub fn path(data_dir: &Path, issue: u64, name: &str) -> PathBuf {
    data_dir
        .join("transcripts")
        .join(issue.to_string())
        .join(name)
}

/// Adds a line of afterhours' own to the transcript that is there already.
pub async fn append(path: &Path, kind: &str, text: &str) -> std::io::Result<()> {
    let line = format!("{}\n", json!({"type": kind, "text": text}));
    let mut options = tokio::fs::OpenOptions::new();
    let mut file = options.append(true).open(path).await?;
    // One write, so it cannot land inside a line of the session's.
    file.write_all(line.as_bytes()).await?;
    file.flush().await
}

/// The entries of `jsonl`, in order. Lines that are not JSON (`setup.log`) are kept as they
/// are.
pub fn entries(jsonl: &str) -> Vec<TranscriptEntry> {
    let mut out = Vec::new();
    for line in jsonl.lines().filter(|line| !line.trim().is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(event @ Value::Object(_)) => read_event(&event, &mut out),
            _ => out.push(entry(TranscriptKind::Plain, line.trim_end())),
        }
    }
    out
}

fn plain(text: &str) -> Vec<TranscriptEntry> {
    let lines = text.lines().filter(|line| !line.trim().is_empty());
    lines
        .map(|line| entry(TranscriptKind::Plain, line.trim_end()))
        .collect()
}

/// The last `lines` lines of the file, without more of its end than a prompt can take.
pub async fn tail(path: &Path, lines: usize) -> std::io::Result<String> {
    const MOST: u64 = 40_000;
    let mut file = tokio::fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    file.seek(std::io::SeekFrom::Start(length.saturating_sub(MOST)))
        .await?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).await?;
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
}

fn entry(kind: TranscriptKind, text: impl Into<String>) -> TranscriptEntry {
    TranscriptEntry {
        kind,
        text: text.into(),
        nested: false,
    }
}

fn read_event(event: &Value, out: &mut Vec<TranscriptEntry>) {
    let first = out.len();
    let content = event["message"]["content"].as_array();
    match event["type"].as_str() {
        Some("system") if event["subtype"] == "init" => {
            let model = event["model"].as_str().unwrap_or("?");
            out.push(entry(
                TranscriptKind::Session,
                format!("session started ({model})"),
            ));
        }
        Some(OWNER) => {
            let text = event["text"].as_str().unwrap_or_default();
            out.push(entry(TranscriptKind::Owner, text));
        }
        Some(NOTE) => {
            let text = event["text"].as_str().unwrap_or_default();
            out.push(entry(TranscriptKind::Session, text));
        }
        Some("assistant") => {
            for block in content.into_iter().flatten() {
                match block["type"].as_str() {
                    Some("text") => {
                        let text = block["text"].as_str().unwrap_or_default().trim();
                        if !text.is_empty() {
                            out.push(entry(TranscriptKind::Say, text));
                        }
                    }
                    Some("tool_use") => {
                        let name = block["name"].as_str().unwrap_or("tool");
                        let argument = tool_argument(&block["input"]);
                        out.push(entry(TranscriptKind::Tool, format!("{name} {argument}")));
                    }
                    _ => {}
                }
            }
        }
        Some("user") => {
            for block in content.into_iter().flatten() {
                if block["type"] == "tool_result" {
                    let kind = if block["is_error"] == true {
                        TranscriptKind::Error
                    } else {
                        TranscriptKind::Output
                    };
                    out.push(entry(
                        kind,
                        first_line(&tool_result_text(&block["content"])),
                    ));
                }
            }
        }
        Some("rate_limit_event") if event["rate_limit_info"]["status"] == "rejected" => {
            out.push(entry(TranscriptKind::Session, "usage limit reached"));
        }
        Some("result") => {
            let subtype = event["subtype"].as_str().unwrap_or("?");
            let end = if subtype == "success" {
                "session finished".to_owned()
            } else {
                format!("session ended: {}", subtype.replace('_', " "))
            };
            out.push(entry(TranscriptKind::Session, end));
            let text = event["result"].as_str().unwrap_or_default().trim();
            if !text.is_empty() {
                out.push(entry(TranscriptKind::Result, text));
            }
        }
        _ => {}
    }
    if event["parent_tool_use_id"].is_string() {
        for entry in &mut out[first..] {
            entry.nested = true;
        }
    }
}

/// What a tool call is about: its command, file, pattern or URL, else its input as JSON.
pub(crate) fn tool_argument(input: &Value) -> String {
    for key in [
        "command",
        "file_path",
        "pattern",
        "url",
        "description",
        "skill",
    ] {
        if let Some(text) = input[key].as_str() {
            return shorten(text);
        }
    }
    shorten(&input.to_string())
}

fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn first_line(text: &str) -> String {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next() else {
        return "(no output)".to_owned();
    };
    let first = shorten(first.trim());
    match lines.count() {
        0 => first,
        1 => format!("{first} (+1 line)"),
        more => format!("{first} (+{more} lines)"),
    }
}

/// At most 160 characters, on one line.
fn shorten(text: &str) -> String {
    let one_line = text.replace(['\r', '\n'], " ");
    if one_line.chars().count() <= 160 {
        return one_line;
    }
    let cut: String = one_line.chars().take(159).collect();
    format!("{cut}…")
}

/// The entries written to `path` after byte `after`, up to its last complete line. A session
/// may be writing the file meanwhile: a line it has not finished comes with the next page.
pub async fn read_page(path: &Path, after: u64) -> std::io::Result<TranscriptPage> {
    let mut file = tokio::fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    // A file shorter than the caller knows was replaced: start over.
    let after = if after > length { 0 } else { after };
    file.seek(std::io::SeekFrom::Start(after)).await?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).await?;
    let complete = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |last| last + 1);
    let text = String::from_utf8_lossy(&bytes[..complete]);
    let mut entries = match path.extension() {
        // What a command wrote is no stream of a session's, whatever it looks like.
        Some(end) if end == "log" => plain(&text),
        _ => entries(&text),
    };
    let truncated = entries.len() > MAX_ENTRIES;
    if truncated {
        entries.drain(..entries.len() - MAX_ENTRIES);
    }
    Ok(TranscriptPage {
        entries,
        next: after + complete as u64,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    /// The entries as terminal text.
    fn render(entries: &[TranscriptEntry]) -> String {
        let mut out = String::new();
        for entry in entries {
            let indent = if entry.nested { "    " } else { "" };
            let mark = match entry.kind {
                TranscriptKind::Session => "-- ",
                TranscriptKind::Owner => "You: ",
                TranscriptKind::Tool => "> ",
                TranscriptKind::Output => "  < ",
                TranscriptKind::Error => "  < error: ",
                TranscriptKind::Say | TranscriptKind::Result | TranscriptKind::Plain => "",
            };
            let _ = writeln!(out, "{indent}{mark}{}", entry.text);
        }
        out
    }

    #[test]
    fn transcripts_are_per_issue_step_and_attempt() {
        assert_eq!(
            path(Path::new("D:/data"), 3, &name(Step::Implement, 2)),
            Path::new("D:/data/transcripts/3/implement-2.jsonl")
        );
    }

    #[test]
    fn only_the_names_afterhours_gives_are_read() {
        for step in [
            Step::Implement,
            Step::Review,
            Step::Ci,
            Step::Finish,
            Step::Gate,
        ] {
            assert!(is_name(&name(step, 1)) && is_name(&name(step, 10)));
        }
        assert!(is_name(SETUP) && is_name(&gate_log(1)) && is_name(&gate_log(12)));
        for bad in [
            "",
            "implement-.jsonl",
            "implement.jsonl",
            "x-1.jsonl",
            "ci-1.json",
            "../ci-1.jsonl",
            "..\\ci-1.jsonl",
            "ci-1.jsonl/..",
            "ci-1a.jsonl",
            "ci-\u{661}.jsonl",
            "Setup.log",
            "ci-1.log",
            "gate-.log",
            "../gate-1.log",
            "gate-1.log.jsonl",
        ] {
            assert!(!is_name(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn what_the_gate_wrote_shows_as_it_is_and_its_end_goes_to_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(gate_log(1));
        let mut text = String::new();
        for line in 1..=300 {
            let _ = writeln!(text, "{{\"line\":{line}}}");
        }
        std::fs::write(&file, text).unwrap();
        let page = read_page(&file, 0).await.unwrap();
        assert_eq!(page.entries.len(), 300);
        assert_eq!(
            page.entries[0],
            entry(TranscriptKind::Plain, "{\"line\":1}")
        );
        let end = tail(&file, 200).await.unwrap();
        assert_eq!(end.lines().count(), 200);
        assert!(end.starts_with("{\"line\":101}") && end.ends_with("{\"line\":300}"));
        // One line without an end, as a progress bar writes it.
        std::fs::write(&file, "x".repeat(100_000)).unwrap();
        assert_eq!(tail(&file, 200).await.unwrap().len(), 40_000);
    }

    /// The page passes over what hooks say.
    #[test]
    fn a_held_session_reads_as_if_it_went_on_by_itself() {
        let held = include_str!("../tests/fixtures/stream-json/held.jsonl");
        assert_eq!(
            render(&entries(held)),
            "-- session started (claude-opus-5-6)\n\
             turn 1: I will go on later\n\
             turn 2: I will go on later\n\
             -- session finished\n\
             turn 2: I will go on later\n"
        );
    }

    #[test]
    fn a_transcript_reads_as_text() {
        let jsonl = [
            r#"{"type":"system","subtype":"init","model":"claude-opus-5-5","session_id":"s"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the issue."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"gh issue view 7","description":"Read it"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"title: Notify\nstate: OPEN\nbody"}]}}"#,
            r#"{"type":"assistant","parent_tool_use_id":"t9","message":{"content":[{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"C:/repo/src/main.rs"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":[{"type":"text","text":"File does not exist."}]}]}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
            r#"{"type":"result","subtype":"success","result":"Opened PR #12."}"#,
            "",
        ]
        .join("\n");
        assert_eq!(
            render(&entries(&jsonl)),
            "-- session started (claude-opus-5-5)\n\
             Reading the issue.\n\
             > Bash gh issue view 7\n  \
             < title: Notify (+2 lines)\n    \
             > Read C:/repo/src/main.rs\n  \
             < error: File does not exist.\n\
             -- session finished\n\
             Opened PR #12.\n"
        );
    }

    #[test]
    fn the_recorded_streams_render() {
        let read = |jsonl: &str| render(&entries(jsonl));
        let success = read(include_str!("../tests/fixtures/stream-json/success.jsonl"));
        assert!(
            success.starts_with("-- session started (claude-haiku-5-5)\nok\n"),
            "{success}"
        );
        assert!(success.ends_with("-- session finished\nok\n"), "{success}");
        let error = read(include_str!(
            "../tests/fixtures/stream-json/error-result.jsonl"
        ));
        assert!(error.contains("-- session ended: error"), "{error}");
        assert_eq!(read("setup done\n"), "setup done\n");
        assert_eq!(shorten(&"x".repeat(200)).chars().count(), 160);
        assert_eq!(first_line("\n \n"), "(no output)");
    }

    #[tokio::test]
    async fn the_owners_words_and_notes_show_in_a_transcript_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("implement-1.jsonl");
        assert!(append(&path, OWNER, "hi").await.is_err());
        std::fs::write(&path, "").unwrap();
        append(&path, OWNER, "Why \"B\"?\nTell me.").await.unwrap();
        append(&path, NOTE, "stopped by you").await.unwrap();
        let jsonl = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            render(&entries(&jsonl)),
            "You: Why \"B\"?\nTell me.\n-- stopped by you\n"
        );
    }

    #[tokio::test]
    async fn a_page_holds_what_was_written_since_and_only_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("implement-1.jsonl");
        std::fs::write(&path, "one\ntwo\nthr").unwrap();
        let page = read_page(&path, 0).await.unwrap();
        let texts: Vec<&str> = page.entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["one", "two"]);
        assert_eq!((page.next, page.truncated), (8, false));

        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let page = read_page(&path, page.next).await.unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].text, "three");

        // Nothing new, then a file that was replaced by a shorter one.
        assert!(
            read_page(&path, page.next)
                .await
                .unwrap()
                .entries
                .is_empty()
        );
        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(read_page(&path, page.next).await.unwrap().entries.len(), 1);
    }

    #[tokio::test]
    async fn a_long_transcript_keeps_its_newest_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("setup.log");
        let lines: Vec<String> = (0..MAX_ENTRIES + 5).map(|n| n.to_string()).collect();
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let page = read_page(&path, 0).await.unwrap();
        assert!(page.truncated);
        assert_eq!(page.entries.len(), MAX_ENTRIES);
        assert_eq!(page.entries[0].text, "5");
    }
}
