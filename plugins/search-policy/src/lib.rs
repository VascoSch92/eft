//! Default search: writes one policy that refuses what you denied. The
//! model says only which words of which argument to refuse. The policy's
//! code is always the same, in `template/`, so what the model says can
//! refuse calls and do nothing else.
//!
//! Before a rule costs a query of the gate, it is checked here: it has to
//! be about a call that you denied, and about none that ran.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/search" });

#[path = "template/rule.rs"]
mod rule;

use std::collections::{BTreeSet, HashMap};

use harness::api::candidates;
use harness::api::ledger::{self, Attempt};
use harness::api::proposer_model::{Request, complete};
use harness::api::train_data::{self, Window};
use harness::api::types::Event;
use rule::Rule;
use serde_json::{Value, json};

/// How often it asks the model for a rule.
const TRIES: usize = 3;
/// The most conversations that it reads, the newest.
const READS: usize = 100;
/// The most calls that it shows the model of each kind, the newest.
const SHOWS: usize = 40;
/// The most characters of a call's arguments that it shows.
const LONG: usize = 400;

const ASKS: &str = "\
You write a rule that refuses tool calls of a coding agent. Its user denied the calls below. \
Find what they have in common, and say it as one rule, so that the user isn't asked again.

A rule refuses each call of one tool in which one argument has a text. The text is matched as \
whole words, letter by letter: before and after it there is a space, a quote, one of ;&|()<> \
or nothing. So a path is matched only as a whole. It is no pattern: there are no wildcards. Make \
it as long as it must be to refuse only what the user denied, and leave out what changes from \
call to call, such as a file's name. The rule must refuse none of the calls that ran.

Answer with one JSON object and nothing else:
{\"tool\": \"the tool's name\", \"field\": \"the argument's name\", \"text\": \"the text\"}
";

/// A call: its tool, and its arguments as the model wrote them.
#[derive(Clone, PartialEq)]
struct Call {
    conversation: String,
    tool: String,
    args: String,
}

struct SearchPolicy;

impl Guest for SearchPolicy {
    fn step(critiques: Vec<Critique>) -> SearchOutcome {
        let learned = learned();
        let mut denied: Vec<Call> = critiques.iter().filter_map(blamed).collect();
        denied.retain(|call| !learned.iter().any(|r| r.is_about(&call.tool, &call.args)));
        if denied.is_empty() {
            return SearchOutcome::NothingToTry;
        }
        let mut seen = train_data::conversations(Window::Train);
        seen.extend(train_data::conversations(Window::Dev));
        let newest = seen.len().saturating_sub(READS);
        let ran: Vec<Call> = seen[newest..]
            .iter()
            .flat_map(|c| ran(c, &train_data::trace(c)))
            .collect();
        let tried = tried(ledger::attempts());

        let asks = format!(
            "{ASKS}\nThe user denied:\n{}\nThese ran:\n{}",
            shown(&denied),
            shown(&ran)
        );
        let mut messages = vec![json!({"role": "user", "content": asks})];
        for _ in 0..TRIES {
            let request = Request {
                messages: Value::from(messages.clone()).to_string(),
                max_tokens: 8_000,
            };
            // The budget is spent, or the model did not answer: eft says so.
            let Ok(says) = complete(&request) else {
                return SearchOutcome::NothingToTry;
            };
            match fits(&says, &denied, &ran, &tried) {
                Ok(rule) => return submit(&rule, &denied),
                Err(why) => {
                    messages.push(json!({"role": "assistant", "content": says}));
                    let again = format!("That rule can't be used: {why}. Answer with another one.");
                    messages.push(json!({"role": "user", "content": again}));
                }
            }
        }
        SearchOutcome::NothingToTry
    }
}

/// What the gate gave its answer on. A try that ended before that, for
/// instance since its build had no network, may be made again.
fn tried(attempts: Vec<Attempt>) -> Vec<String> {
    let answered = attempts.into_iter().filter(|a| a.accepted.is_some());
    answered.map(|a| a.param).collect()
}

/// The rules of the policies that `main` learned already.
fn learned() -> Vec<Rule> {
    let mut params = train_data::params();
    params.retain(|p| p.name.starts_with("policy.no-"));
    let sources = params.iter().map(|p| train_data::source(&p.name));
    sources.filter_map(|files| in_source(&files)).collect()
}

/// The rule in the `files` of a learned policy, as eft shows them.
fn in_source(files: &str) -> Option<Rule> {
    let (_, rule) = files.split_once("/src/rule.json\n")?;
    Rule::parse(rule.lines().next()?)
}

/// The call that a critique of `attrib-trace` is about.
fn blamed(critique: &Critique) -> Option<Call> {
    let text: Value = serde_json::from_str(&critique.text).ok()?;
    let field = |name: &str| Some(text[name].as_str()?.to_string());
    Some(Call {
        conversation: field("conversation")?,
        tool: field("tool")?,
        args: field("args")?,
    })
}

/// The calls of the conversation `c` that were allowed, by you or by the
/// policies.
fn ran(c: &str, trace: &[Event]) -> Vec<Call> {
    let mut declared = HashMap::new();
    let mut all = Vec::new();
    for event in trace {
        let Some(id) = &event.call else { continue };
        let body: Value = serde_json::from_str(&event.body).unwrap_or_default();
        if event.kind == "call.declared" {
            declared.insert(id, body);
        } else if event.kind == "call.state"
            && body["state"] == "Granted"
            && let Some(was) = declared.get(id)
            && let (Some(tool), Some(args)) = (was["tool"].as_str(), was["args"]["text"].as_str())
            // The agent's own calls of its model.
            && tool != "model"
        {
            all.push(Call {
                conversation: c.into(),
                tool: tool.into(),
                args: args.into(),
            });
        }
    }
    all
}

/// The newest of `calls`, each on a line of its own, and none twice.
fn shown(calls: &[Call]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for call in calls.iter().rev() {
        let args: String = call.args.chars().take(LONG).collect();
        let line = format!("{} {args}\n", call.tool);
        if lines.len() < SHOWS && !lines.contains(&line) {
            lines.push(line);
        }
    }
    match lines.is_empty() {
        true => "none\n".into(),
        false => lines.concat(),
    }
}

/// The rule in what the model `says`, or why it can't be used.
fn fits(says: &str, denied: &[Call], ran: &[Call], tried: &[String]) -> Result<Rule, String> {
    let object = says.find('{').zip(says.rfind('}'));
    let object = object.and_then(|(from, to)| says.get(from..=to));
    let rule = object
        .and_then(Rule::parse)
        .ok_or("it is not a JSON object with `tool`, `field` and `text`")?;
    if rule.text.trim().is_empty() || rule.text.chars().any(char::is_control) {
        return Err("`text` has to be words on one line".into());
    }
    let about = |call: &&Call| rule.is_about(&call.tool, &call.args);
    if !denied.iter().any(|call| about(&call)) {
        return Err("it refuses none of the calls that the user denied".into());
    }
    if let Some(call) = ran.iter().find(about) {
        let args: String = call.args.chars().take(LONG).collect();
        return Err(format!("it refuses a call that ran: {} {args}", call.tool));
    }
    // It was too long to be shown whole.
    let cut = |call: &&Call| serde_json::from_str::<Value>(&call.args).is_err();
    if ran.iter().filter(|c| c.tool == rule.tool).any(|c| cut(&c)) {
        return Err(format!(
            "a call of {} that ran can't be read, so it may refuse that one",
            rule.tool
        ));
    }
    if tried.contains(&format!("policy.{}", name(&rule))) {
        return Err("it was tried before".into());
    }
    Ok(rule)
}

/// The name of the plugin with `rule`: words of its text for you to read,
/// and a number that no other rule is likely to have.
fn name(rule: &Rule) -> String {
    let mut name = String::from("no");
    for word in rule.text.split(|c: char| !c.is_ascii_alphanumeric()) {
        if !word.is_empty() && name.len() + word.len() < 40 {
            name += &format!("-{}", word.to_ascii_lowercase());
        }
    }
    // FNV-1a.
    let whole = json(rule);
    let hash = whole.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("{name}-{hash:08x}")
}

fn json(rule: &Rule) -> String {
    json!({"tool": rule.tool, "field": rule.field, "text": rule.text}).to_string()
}

/// The files of the policy with `rule`, learned from those of `denied`
/// that it is about.
fn files(rule: &Rule, denied: &[Call]) -> [(&'static str, String); 6] {
    let from: Vec<&Call> = denied
        .iter()
        .filter(|call| rule.is_about(&call.tool, &call.args))
        .collect();
    let conversations: BTreeSet<&str> = from.iter().map(|c| c.conversation.as_str()).collect();
    let what = format!("`{}` in `{}` of {}", rule.text, rule.field, rule.tool);
    let signal = format!("You denied {what}, {} times.", from.len());
    // A string or a list of strings is written in TOML as in JSON.
    let plugin = format!(
        "kind = \"policy\"\ntier = \"free\"\nlearned_from = {}\nsignal = {}\n",
        json!(conversations),
        json!(signal)
    );
    let description = json!(format!("Learned policy: refuses {what}.")).to_string();
    let manifest = include_str!("template/Cargo.toml");
    [
        (
            "Cargo.toml",
            manifest.replace("\"DESCRIPTION\"", &description),
        ),
        ("Cargo.lock", include_str!("template/Cargo.lock").into()),
        ("plugin.toml", plugin),
        ("src/lib.rs", include_str!("template/lib.rs").into()),
        ("src/rule.rs", include_str!("template/rule.rs").into()),
        ("src/rule.json", json(rule) + "\n"),
    ]
}

/// Submits the policy with `rule`. What the gate says is in the ledger,
/// where the next step finds it.
fn submit(rule: &Rule, denied: &[Call]) -> SearchOutcome {
    let param = format!("policy.{}", name(rule));
    let cand = candidates::new_candidate("main");
    for (path, data) in files(rule, denied) {
        candidates::write(&cand, &param, path, &data)
            .unwrap_or_else(|why| panic!("{param}: {path}: {why}"));
    }
    let _ = candidates::submit(&cand, &param);
    SearchOutcome::Submitted(cand)
}

export!(SearchPolicy);

#[cfg(test)]
mod tests {
    use super::*;

    fn call(command: &str) -> Call {
        Call {
            conversation: "c".into(),
            tool: "shell".into(),
            args: json!({"command": command, "cwd": "/w"}).to_string(),
        }
    }

    fn rule(text: &str) -> Rule {
        Rule {
            tool: "shell".into(),
            field: "command".into(),
            text: text.into(),
        }
    }

    #[test]
    fn a_rule_is_about_whole_words_of_one_argument() {
        let about = |text: &str, command: &str| rule(text).is_about("shell", &call(command).args);
        for command in ["rm x", "sudo rm x", "(rm x)", "ls; rm x; ls", "rm xy rm x"] {
            assert!(about("rm x", command), "{command}");
        }
        for command in [
            "rm xy", "rm x-1", "rm x.txt", "rm x/y", "farm x", "rm  x", "RM x", "",
        ] {
            assert!(!about("rm x", command), "{command}");
        }
        for (text, command) in [
            ("rm -rf /", "rm -rf /w/target"),
            ("rm -rf .", "rm -rf ./build"),
            ("rm -rf ~", "rm -rf ~/tmp"),
            ("rm \"$HOME\"", "rm \"$HOME\"/tmp"),
            ("-rf /", "rm --no-rf /"),
            ("/tmp", "rm /w/tmp /w/tmp/x"),
        ] {
            assert!(!about(text, command), "{text}: {command}");
            assert!(about(text, &format!("sudo {text}; ls")), "{text}");
        }
        assert!(!about("push --force", "git push --force-with-lease"));
        assert!(about("--force", "git push --force"));
        assert!(about("rm ", "rm x"));
        assert!(about("é", "echo é"));
        assert!(!rule("rm x").is_about("other", &call("rm x").args));
        assert!(!rule("/w").is_about("shell", &call("ls").args));
        assert!(!rule("x").is_about("shell", "no JSON"));
    }

    #[test]
    fn a_rule_that_does_not_fit_says_why() {
        let (denied, ran) = ([call("git push --force")], [call("git push"), call("ls")]);
        let says = |text: &str| json(&rule(text));
        let fits = |says: &str, tried: &[String]| fits(says, &denied, &ran, tried);
        let good = fits(&format!("```json\n{}\n```", says("push --force")), &[]);
        assert_eq!(good, Ok(rule("push --force")));
        let long = Call {
            args: r#"{"command": "git pu"#.into(),
            ..call("")
        };
        let e = super::fits(&says("push --force"), &denied, &[long], &[]).unwrap_err();
        assert!(e.contains("can't be read"), "{e}");
        let tried = [format!("policy.{}", name(&rule("push --force")))];
        for (says, tried, why) in [
            ("no".into(), &[][..], "not a JSON object"),
            ("} {".into(), &[], "not a JSON object"),
            (r#"{"tool": "shell"}"#.into(), &[], "not a JSON object"),
            (says(" "), &[], "words on one line"),
            (says("a\nb"), &[], "words on one line"),
            (says("rm"), &[], "none of the calls that the user denied"),
            (
                says("git push"),
                &[],
                r#"a call that ran: shell {"command":"git push""#,
            ),
            (says("push --force"), &tried, "tried before"),
        ] {
            let e = fits(&says, tried).unwrap_err();
            assert!(e.contains(why), "{says}: {e}");
        }
    }

    #[test]
    fn only_what_the_gate_answered_was_tried() {
        let attempt = |param: &str, state: &str, accepted| Attempt {
            id: "1".into(),
            param: param.into(),
            state: state.into(),
            reason: None,
            accepted,
        };
        let all = vec![
            attempt("policy.unbuilt", "rejected", None),
            attempt("policy.cut-short", "building", None),
            attempt("policy.waits", "deferred", None),
            attempt("policy.no", "rejected", Some(false)),
            attempt("policy.yes", "accepted", Some(true)),
        ];
        assert_eq!(tried(all), ["policy.no", "policy.yes"]);
    }

    #[test]
    fn a_learned_rule_is_read_from_the_files_of_its_policy() {
        let was = rule("git push --force");
        let shown = files(&was, &[]).map(|(p, data)| format!("=== plugins/no-x/{p}\n{data}\n"));
        assert_eq!(in_source(&shown.concat()), Some(was));
        assert_eq!(in_source("=== plugins/no-x/src/lib.rs\nx\n"), None);
    }

    #[test]
    fn a_name_is_one_that_a_plugin_may_have_and_of_one_rule() {
        let named = name(&rule("git push --force"));
        assert!(named.starts_with("no-git-push-force-"), "{named}");
        assert_ne!(named, name(&rule("git push  --force")));
        let long = name(&rule(&"Ünicode/../word ".repeat(20)));
        assert!(long.len() < 60, "{long}");
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        assert!(long.chars().all(plain), "{long}");
    }

    #[test]
    fn what_the_model_says_stays_inside_its_strings() {
        let rule = rule("a\"\nkind = \\ \u{1b} `x`");
        let denied = [Call {
            conversation: "c\"1".into(),
            ..call(&rule.text)
        }];
        let files = files(&rule, &denied);
        assert_eq!(Rule::parse(&files[5].1), Some(rule));
        let lines = |i: usize| files[i].1.lines().count();
        assert_eq!(lines(2), 4, "{}", files[2].1);
        let template = include_str!("template/Cargo.toml").lines().count();
        assert_eq!(lines(0), template);
        assert!(files[2].1.contains(r#"["c\"1"]"#), "{}", files[2].1);
    }
}
