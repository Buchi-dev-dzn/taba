//! Structured errors and the JSON envelope shared by all commands.
//!
//! Every error has a stable code (`E_...`), a one-line message, optional
//! details and a list of next steps. The exit code follows from the code
//! (design v0.2, section 4, "Exit codes").

use serde_json::{Map, Value, json};
use std::io;

#[derive(Debug, Clone)]
pub struct TabaError {
    pub code: &'static str,
    pub message: String,
    pub details: Option<Box<Value>>,
    pub next: Vec<Next>,
}

/// One suggested next action. `command` is set when there is one to run.
#[derive(Debug, Clone)]
pub struct Next {
    pub what: String,
    pub command: Option<String>,
}

impl Next {
    pub fn run(what: &str, command: impl Into<String>) -> Next {
        Next {
            what: what.to_string(),
            command: Some(command.into()),
        }
    }

    pub fn just(what: &str) -> Next {
        Next {
            what: what.to_string(),
            command: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("do".into(), json!(self.what));
        if let Some(c) = &self.command {
            m.insert("command".into(), json!(c));
        }
        Value::Object(m)
    }
}

pub type Result<T> = std::result::Result<T, TabaError>;

impl TabaError {
    pub fn new(code: &'static str, message: impl Into<String>) -> TabaError {
        TabaError {
            code,
            message: message.into(),
            details: None,
            next: Vec::new(),
        }
    }

    pub fn details(mut self, details: Value) -> TabaError {
        self.details = Some(Box::new(details));
        self
    }

    pub fn next(mut self, next: Next) -> TabaError {
        self.next.push(next);
        self
    }

    pub fn usage(message: impl Into<String>) -> TabaError {
        TabaError::new("E_USAGE", message)
    }

    pub fn state(message: impl Into<String>) -> TabaError {
        TabaError::new("E_STATE", message)
    }

    /// Exit status for this error's code.
    pub fn exit_code(&self) -> u8 {
        exit_code(self.code)
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("code".into(), json!(self.code));
        m.insert("message".into(), json!(self.message));
        m.insert(
            "details".into(),
            self.details.as_ref().map_or(json!({}), |d| (**d).clone()),
        );
        m.insert(
            "next".into(),
            Value::Array(self.next_steps().iter().map(Next::to_json).collect()),
        );
        Value::Object(m)
    }

    /// The next steps to show: the ones given for this error, else a default
    /// for its code, so there is always at least one.
    pub fn next_steps(&self) -> Vec<Next> {
        if self.next.is_empty() {
            default_next(self.code)
        } else {
            self.next.clone()
        }
    }
}

/// Next steps for an error that names none itself. Like all `next` steps,
/// they never suggest `kill` or an override.
fn default_next(code: &str) -> Vec<Next> {
    let ask = Next::just("ask the human");
    match code {
        "E_USAGE" => vec![Next::run("see the usage", "taba --help")],
        "E_INVALID_IDENT" => vec![Next::just("use a name the message allows, then retry")],
        "E_FORCE_NEEDS_REASON" => vec![Next::just("give the reason with --reason TEXT")],
        "E_CONFIG" => vec![
            Next::just("fix the setting the message names, then retry"),
            ask,
        ],
        "E_NOT_FOUND" => vec![Next::run("list the current services", "taba ps")],
        "E_CONFLICT" => vec![Next::run("check the current services", "taba ps"), ask],
        "E_LEASE_LIVE" => vec![
            Next::just("wait for the live lease to end, or ask its holder to hand over"),
            ask,
        ],
        "E_SIGNAL_FAILED" => vec![Next::run("check the service", "taba ps"), ask],
        _ => vec![ask],
    }
}

impl From<io::Error> for TabaError {
    fn from(e: io::Error) -> TabaError {
        use crate::state::{BadLockTimeout, StateFile};
        if let Some(b) = crate::state::lock_busy(&e) {
            let mut details = json!({ "path": b.path, "waited_secs": b.waited.as_secs_f64() });
            if let Some(pid) = b.holder_pid {
                details["holder_pid"] = json!(pid);
            }
            return TabaError::new("E_BUSY", b.to_string())
                .details(details)
                .next(Next::just(
                    "retry; if it stays busy, check that the holder process is not suspended or stuck",
                ));
        }
        if let Some(b) = e.get_ref().and_then(|i| i.downcast_ref::<BadLockTimeout>()) {
            return TabaError::new("E_CONFIG", b.to_string())
                .details(json!({ "source": "env", "key": "TABA_LOCK_TIMEOUT", "value": b.0 }));
        }
        let Some(u) = crate::state::unreadable(&e) else {
            return TabaError::state(e.to_string()).next(Next::just(
                "check that $TABA_HOME is readable and writable and has free space, then retry",
            ));
        };
        let (what, next) = match &u.file {
            StateFile::Service { scope, name } => (
                format!("service record {scope}/{name}"),
                Next::run(
                    "remove the unreadable record and its log (a process it started is no longer tracked)",
                    format!("taba rm {scope}/{name} --force --reason 'unreadable record'"),
                ),
            ),
            StateFile::Scope(scope) => (
                format!("scope record {scope}"),
                Next::run(
                    "remove the unreadable scope record (its lease is lost)",
                    format!("taba rm --scope {scope} --force --reason 'unreadable scope record'"),
                ),
            ),
            StateFile::Other => (
                "state file".to_string(),
                Next::just("inspect or move the file aside; taba does not replace damaged state"),
            ),
        };
        TabaError::state(format!("unreadable {what}: {u}"))
            .details(json!({ "path": u.path, "reason": "unreadable", "cause": u.error }))
            .next(next)
    }
}

/// `W_STATE_SKIPPED` for each unreadable state file a listing skipped.
pub fn skipped_warnings() -> Vec<Warning> {
    crate::state::take_skipped()
        .into_iter()
        .map(|message| Warning {
            code: "W_STATE_SKIPPED",
            message,
            details: None,
        })
        .collect()
}

pub fn exit_code(code: &str) -> u8 {
    match code {
        "E_USAGE"
        | "E_NO_SCOPE"
        | "E_INVALID_IDENT"
        | "E_FORCE_NEEDS_REASON"
        | "E_ENV_REQUIRED" => 2,
        "E_NOT_OWNER" | "E_SCOPE_HELD" | "E_LEASE_LIVE" | "E_LOCKED" | "E_BUSY" | "E_BORROWED"
        | "E_NO_CLAIMANT" | "E_CONFLICT" | "E_STILL_RUNNING" | "E_NO_INPUT" | "E_NOT_RUNNING"
        | "E_NO_RELOAD" => 3,
        "E_PORT_IN_USE" | "E_PORT_CLAIMED" | "E_NO_FREE_PORT" | "E_START_FAILED"
        | "E_NOT_READY" => 4,
        "E_NOT_FOUND" | "E_DANGLING" | "E_NO_PROJECT" => 5,
        _ => 1,
    }
}

/// A non-fatal warning (`W_...`), shown in `warnings[]` or on stderr.
#[derive(Debug, Clone)]
pub struct Warning {
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}

impl Warning {
    pub fn to_json(&self) -> Value {
        let mut warning = json!({ "code": self.code, "message": self.message });
        if let Some(details) = &self.details {
            warning["details"] = details.clone();
        }
        warning
    }
}

/// What a command produced. `body` holds the command's JSON fields (without
/// `ok`, `warnings` and `error`); `text` is the human-readable form.
/// `failure` is set when the command did part of its work but must still
/// report an error (for example `stop --scope` with one refused service).
pub struct Output {
    pub body: Map<String, Value>,
    pub text: String,
    pub warnings: Vec<Warning>,
    pub failure: Option<TabaError>,
}

impl Output {
    pub fn new(body: Value, text: String) -> Output {
        let body = match body {
            Value::Object(m) => m,
            other => {
                let mut m = Map::new();
                m.insert("result".into(), other);
                m
            }
        };
        Output {
            body,
            text,
            warnings: Vec::new(),
            failure: None,
        }
    }
}

/// Prints a finished command and returns its exit status.
pub fn emit(json_mode: bool, res: Result<Output>) -> u8 {
    let mut collected = skipped_warnings();
    collected.extend(crate::lease::take_foreign());
    match res {
        Ok(mut out) => {
            out.warnings.extend(collected);
            let code = out.failure.as_ref().map_or(0, TabaError::exit_code);
            if json_mode {
                let mut m = Map::new();
                m.insert("ok".into(), json!(out.failure.is_none()));
                m.extend(out.body);
                if let Some(f) = &out.failure {
                    m.insert("error".into(), f.to_json());
                }
                m.insert(
                    "warnings".into(),
                    Value::Array(out.warnings.iter().map(Warning::to_json).collect()),
                );
                print_json(&Value::Object(m));
            } else {
                if !out.text.is_empty() {
                    println!("{}", out.text);
                }
                for w in &out.warnings {
                    eprintln!("taba: warning: {}", w.message);
                }
                if let Some(f) = &out.failure {
                    eprintln!("taba: {}", f.message);
                }
            }
            code
        }
        Err(e) => {
            if json_mode {
                print_json(&json!({
                    "ok": false,
                    "error": e.to_json(),
                    "warnings": collected.iter().map(Warning::to_json).collect::<Vec<_>>(),
                }));
            } else {
                for w in &collected {
                    eprintln!("taba: warning: {}", w.message);
                }
                eprintln!("taba: {}", e.message);
                for n in e.next_steps() {
                    match &n.command {
                        Some(c) => eprintln!("  next: {}: {c}", n.what),
                        None => eprintln!("  next: {}", n.what),
                    }
                }
            }
            e.exit_code()
        }
    }
}

pub fn print_json(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).expect("JSON values always serialize")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_always_have_details_and_a_next_step() {
        for code in [
            "E_USAGE",
            "E_INVALID_IDENT",
            "E_FORCE_NEEDS_REASON",
            "E_CONFIG",
            "E_NOT_FOUND",
            "E_CONFLICT",
            "E_LEASE_LIVE",
            "E_SIGNAL_FAILED",
            "E_STATE",
        ] {
            let v = TabaError::new(code, "a message").to_json();
            assert_eq!(v["details"], json!({}), "{v}");
            let next = v["next"].as_array().unwrap();
            assert!(!next.is_empty(), "{v}");
            assert!(next.iter().all(|n| n["do"].is_string()), "{v}");
            assert!(!v["next"].to_string().contains("--force"), "{v}");
        }
        // Steps given for the error itself replace the default ones.
        let v = TabaError::usage("a message")
            .details(json!({ "a": 1 }))
            .next(Next::just("do this"))
            .to_json();
        assert_eq!(v["details"], json!({ "a": 1 }));
        assert_eq!(v["next"], json!([{ "do": "do this" }]));
    }

    #[test]
    fn warning_without_details_keeps_its_json_shape() {
        let warning = Warning {
            code: "W_NOTICE",
            message: "a notice".into(),
            details: None,
        };
        assert_eq!(
            warning.to_json(),
            json!({"code":"W_NOTICE","message":"a notice"})
        );
    }
}
