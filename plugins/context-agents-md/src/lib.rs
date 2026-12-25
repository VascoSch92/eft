//! Adds the `AGENTS.md` of the workspace to the system prompt: what the
//! repo tells agents about how to work in it.
//!
//! eft reads the file once in a conversation and logs it, so a change to it
//! counts in the next conversation. To load another file, change `FILE`.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/projection" });

use harness::api::log_read;
use serde_json::Value;

/// Its path in the workspace.
const FILE: &str = "AGENTS.md";

/// The most of it that the prompt holds: about 8,000 tokens. It is also at
/// most a quarter of the budget.
const MAX_BYTES: u64 = 32 << 10;

/// The most that is dropped of a file that is cut, to end at a whole line.
const LINE_BYTES: usize = 1 << 10;

/// Events read at a time.
const PAGE: u32 = 256;

/// What the log has of the file: the first `context.files` that names it.
fn logged(at: Seqno) -> Option<Value> {
    let mut start = 1;
    while start <= at {
        let events = log_read::read(start, PAGE);
        start = events.last()?.seq + 1;
        for e in events.iter().filter(|e| e.kind == "context.files") {
            let body: Value = serde_json::from_str(&e.body).unwrap_or(Value::Null);
            let files = body["files"].as_array().into_iter().flatten();
            if let Some(file) = files.into_iter().find(|f| f["path"] == FILE) {
                return Some(file.clone());
            }
        }
    }
    None
}

/// What the prompt says of the file, whose start is `text`. With `cut`,
/// more comes after it.
fn section(text: &str, cut: bool) -> String {
    // The last line may be cut in the middle. A very long one stays so.
    let text = match text.rfind('\n') {
        Some(end) if cut && text.len() - end <= LINE_BYTES => &text[..end],
        _ => text,
    };
    let text = text.trim();
    if text.is_empty() && !cut {
        return String::new();
    }
    let more = if cut {
        format!("\n[eft cut {FILE} here. Read the file for the rest.]")
    } else {
        String::new()
    };
    format!(
        "The workspace's {FILE} says how to work in it. Follow it, but what the user says \
         comes first.\n<{FILE}>\n{text}{more}\n</{FILE}>"
    )
}

struct ContextAgentsMd;

impl Guest for ContextAgentsMd {
    fn files() -> Vec<String> {
        vec![FILE.into()]
    }

    fn view(at: Seqno, budget_tokens: u32) -> String {
        let Some(file) = logged(at) else {
            return String::new();
        };
        if let Some(why) = file["error"].as_str() {
            return format!("[eft did not load the workspace's {FILE}: {why}]");
        }
        let Some(digest) = file["content"]["blob"].as_str() else {
            return String::new();
        };
        // A token counts as four bytes, so this is a quarter of the budget.
        let most = MAX_BYTES.min(budget_tokens.into());
        let size = file["content"]["size"].as_u64().unwrap_or(0);
        let left_out = file["left_out"].as_u64().unwrap_or(0);
        let text = log_read::blob(digest, most as u32).unwrap_or_default();
        section(&text, size > most || left_out > 0)
    }
}

export!(ContextAgentsMd);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_is_cut_ends_at_a_whole_line_and_says_so() {
        let whole = section("# Rules\nUse tabs.\n", false);
        assert!(whole.ends_with("<AGENTS.md>\n# Rules\nUse tabs.\n</AGENTS.md>"));
        let cut = section("# Rules\nUse ta", true);
        assert!(cut.contains("# Rules\n[eft cut AGENTS.md here."), "{cut}");
        assert!(!cut.contains("Use ta"), "{cut}");
        assert_eq!(section(" \n", false), "");
        // The cut is in a line too long to drop.
        let long = "x".repeat(LINE_BYTES + 1);
        for start in ["", "\n", "# Rules\n"] {
            let cut = section(&format!("{start}{long}"), true);
            assert!(cut.contains(&format!("{long}\n[eft cut")), "{cut}");
        }
    }
}
