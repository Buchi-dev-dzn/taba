//! Argument errors in JSON mode and `--help`; no service is started.
mod common;
use common::*;
use serde_json::Value;

fn usage_error(f: &Fixture, args: &[&str]) -> Value {
    let out = f
        .cmd(&f.outside, args)
        .env("TABA_OUTPUT", "json")
        .output()
        .unwrap();
    assert_eq!(exit(&out), 2, "{}", text(&out));
    assert!(out.stderr.is_empty(), "{}", text(&out));
    let v = json(&out);
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error"]["code"], "E_USAGE", "{v}");
    v
}

#[test]
fn json_usage_errors_name_the_argument_and_the_subcommand_help() {
    let f = Fixture::new("cli");
    // The missing argument is named, and next points to the subcommand's
    // help rather than a placeholder.
    let v = usage_error(&f, &["run", "--name", "w"]);
    let e = &v["error"];
    assert!(e["message"].as_str().unwrap().contains("<CMD>"), "{v}");
    assert_eq!(e["details"]["arguments"][0], "<CMD>...", "{v}");
    assert!(
        e["details"]["usage"]
            .as_str()
            .unwrap()
            .starts_with("taba run "),
        "{v}"
    );
    assert_eq!(e["next"][0]["command"], "taba run --help", "{v}");

    for (args, arg, help) in [
        (
            &["stop", "--timeout", "soon", "x"][..],
            "--timeout",
            "taba stop --help",
        ),
        (
            &["lease", "end", "--bogus"][..],
            "--bogus",
            "taba lease end --help",
        ),
        (
            &["run", "--name", "w", "--port", "nope", "--", "x"][..],
            "--port",
            "taba run --help",
        ),
    ] {
        let v = usage_error(&f, args);
        let e = &v["error"];
        assert!(
            e["message"].as_str().unwrap().contains(arg),
            "{args:?}: {v}"
        );
        assert!(
            e["details"]["arguments"][0]
                .as_str()
                .unwrap()
                .starts_with(arg),
            "{v}"
        );
        assert_eq!(e["next"][0]["command"], help, "{args:?}: {v}");
    }
    let v = usage_error(&f, &["stopp", "--json"]);
    assert_eq!(v["error"]["details"]["subcommand"], "stopp", "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("'stop'"),
        "{v}"
    );
    assert_eq!(v["error"]["next"][0]["command"], "taba --help", "{v}");
}

#[test]
fn help_describes_every_flag() {
    let f = Fixture::new("help");
    let out = f.taba(&f.outside, &["run", "--help"]);
    assert!(out.status.success(), "{}", text(&out));
    let help = String::from_utf8_lossy(&out.stdout);
    for flag in ["--ttl <TTL>", "--service-ttl <SERVICE_TTL>"] {
        let line = help
            .lines()
            .position(|l| l.trim_start().starts_with(flag))
            .unwrap_or_else(|| panic!("{flag} missing:\n{help}"));
        let description = help.lines().nth(line + 1).unwrap_or("").trim();
        assert!(
            !description.is_empty() && !description.starts_with('-'),
            "{flag} has no description:\n{help}"
        );
    }
    // Help stays plain text with exit 0, also when JSON output is requested.
    let out = f
        .cmd(&f.outside, &["gc", "--help"])
        .env("TABA_OUTPUT", "json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("--dry-run"));
}

/// Errors that need no other agent. `json` checks the envelope of each; the
/// codes not listed here get the same check in the other tests' failures.
#[test]
fn every_error_has_details_and_a_next_step() {
    let f = Fixture::new("envelope");
    let a = f.wt_a.as_path();
    let web = f.taba(
        a,
        &[
            "run",
            "--name",
            "web",
            "--json",
            "--",
            PY,
            "-c",
            "import time; time.sleep(600)",
        ],
    );
    let id = json(&web)["service"].as_str().expect("started").to_string();
    for (cwd, args, code) in [
        (a, &["disown", "web"][..], "E_NO_CLAIMANT"),
        (a, &["claim", &id], "E_USAGE"),
        (a, &["stop", "nope"], "E_NOT_FOUND"),
        (a, &["release", "b-nope"], "E_NOT_FOUND"),
        (a, &["move", "web", "--to", "no-such-scope"], "E_NOT_FOUND"),
        (a, &["whoami", "--agent", "not valid"], "E_INVALID_IDENT"),
        (a, &["stop", "web", "--force"], "E_FORCE_NEEDS_REASON"),
        (a, &["rm", "web"], "E_STILL_RUNNING"),
        (&f.wt_b, &["stop", &id], "E_NOT_OWNER"),
        (
            &f.wt_b,
            &[
                "borrow",
                "--mut",
                &id,
                "--",
                PY,
                "-c",
                "raise SystemExit(7)",
            ],
            "E_BORROW_COMMAND",
        ),
        (&f.outside, &["stop", "web"], "E_NO_SCOPE"),
        (a, &["up"], "E_NO_PROJECT"),
    ] {
        let out = f
            .cmd(cwd, args)
            .env("TABA_OUTPUT", "json")
            .output()
            .unwrap();
        let v = json(&out);
        let e = &v["error"];
        assert_eq!(e["code"], code, "{args:?}: {v}");
        assert!(!e["next"].to_string().contains("--force"), "{args:?}: {v}");
        match code {
            "E_NO_CLAIMANT" => {
                assert_eq!(e["details"]["service"], id.as_str(), "{v}");
                assert_eq!(e["next"][0]["command"], format!("taba stop {id}"), "{v}");
            }
            "E_BORROW_COMMAND" => assert_eq!(e["details"]["exit_code"], 7, "{v}"),
            _ => {}
        }
    }

    // Settings and state that cannot be read.
    std::fs::write(f.home().join("config.toml"), "lease_ttl = \"soon\"\n").unwrap();
    let v = json(&f.taba(a, &["whoami", "--json"]));
    assert_eq!(v["error"]["code"], "E_CONFIG", "{v}");
    std::fs::remove_file(f.home().join("config.toml")).unwrap();
    let file = f.root.join("a-file");
    std::fs::write(&file, "").unwrap();
    let out = f
        .cmd(a, &["whoami", "--json"])
        .env("TABA_HOME", &file)
        .output()
        .unwrap();
    assert_eq!(json(&out)["error"]["code"], "E_STATE");
}
