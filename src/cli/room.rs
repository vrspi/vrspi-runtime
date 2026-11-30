//! `vrspi room ...` — company rooms over the socket API.
//!
//! The host drives rooms from an ordinary terminal; an agent uses the same
//! commands from inside its pane, where `--as-agent` marks it as acting for
//! its own seat rather than as the host.

use crate::api::schema::{
    Method, Request, RoomAllowanceParams, RoomCreateParams, RoomDeliveryAckParams,
    RoomEventListParams, RoomEvidenceKindValue, RoomEvidenceRefValue, RoomLifecycleParams,
    RoomLifecycleValue, RoomListParams, RoomMemberAddParams, RoomMemberBindParams,
    RoomMemberGrantParams, RoomMemberTargetParams, RoomMemoryPutParams, RoomMemorySearchParams,
    RoomMemoryTargetParams, RoomPostParams, RoomTargetParams, RoomTaskCommandParams,
    RoomTaskCreateParams, RoomTaskListParams,
};

/// Pane ID of the calling agent, when the caller asked to act as its seat.
///
/// Absent this the server treats the caller as the host, so an agent must opt
/// in explicitly rather than being inferred from its environment.
fn agent_caller(args: &RoomArgs) -> Option<String> {
    if !args.has("--as-agent") {
        return None;
    }
    crate::brand::env_var(
        crate::integration::VRSPI_PANE_ID_ENV_VAR,
        crate::integration::HERDR_PANE_ID_ENV_VAR,
    )
    .ok()
    .filter(|value| !value.trim().is_empty())
}

/// Parse once so option-looking text inside a value never becomes an option.
#[derive(Debug)]
struct RoomArgs {
    positional: Vec<String>,
    flags: std::collections::BTreeMap<String, Vec<String>>,
}

const VALUE_FLAGS: &[&str] = &[
    "--objective",
    "--workspace",
    "--role",
    "--root",
    "--key",
    "--owner",
    "--depends-on",
    "--epoch",
    "--reason",
    "--lease-ms",
    "--evidence",
    "--after",
    "--limit",
    "--record",
    "--revision",
    "--summary",
    "--body",
    "--tags",
];
const BOOL_FLAGS: &[&str] = &[
    "--as-agent",
    "--orchestrator",
    "--revoke",
    "--ready",
    "--help",
];

impl RoomArgs {
    fn has(&self, flag: &str) -> bool {
        self.flags.contains_key(flag)
    }
}

fn parse_args(args: &[String]) -> Result<RoomArgs, String> {
    let mut parsed = RoomArgs {
        positional: Vec::new(),
        flags: Default::default(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            parsed.positional.extend(iter.cloned());
            break;
        }
        if !arg.starts_with('-') {
            parsed.positional.push(arg.clone());
            continue;
        }
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
        let name = if name == "-h" { "--help" } else { name };
        let value = if VALUE_FLAGS.contains(&name) {
            let value = inline
                .or_else(|| iter.next().map(String::as_str))
                .ok_or_else(|| format!("{name} requires a value"))?;
            if value.is_empty() || (inline.is_none() && value.starts_with('-')) {
                return Err(format!("{name} requires a value; got {value:?} (use {name}=VALUE for option-looking text)"));
            }
            validate_flag_value(name, value)?;
            value.to_owned()
        } else if BOOL_FLAGS.contains(&name) {
            if inline.is_some() {
                return Err(format!("{name} does not take a value: {arg:?}"));
            }
            String::new()
        } else {
            return Err(format!("unknown option {arg:?}"));
        };
        if name != "--evidence" && parsed.has(name) {
            return Err(format!("duplicate option {name}"));
        }
        parsed.flags.entry(name.into()).or_default().push(value);
    }
    validate_command(&parsed)?;
    Ok(parsed)
}

fn validate_flag_value(name: &str, value: &str) -> Result<(), String> {
    let valid = match name {
        "--revision" | "--epoch" | "--lease-ms" | "--after" => value.parse::<u64>().is_ok(),
        "--limit" => value.parse::<u32>().is_ok(),
        "--depends-on" => value.split(',').all(|id| {
            id.trim().strip_prefix("task_").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit())
            })
        }),
        "--evidence" => {
            let parts = value.splitn(3, ':').collect::<Vec<_>>();
            parts.len() == 3 && parts.iter().all(|part| !part.trim().is_empty())
        }
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err(format!("invalid value for {name}: {value:?}"))
    }
}

fn validate_command(args: &RoomArgs) -> Result<(), String> {
    let words = args
        .positional
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let (count, allowed): (usize, &[&str]) = match words.as_slice() {
        [] => (0, &[]),
        ["help", ..] => (1, &[]),
        ["create", ..] => (3, &["--objective"]),
        ["list", ..] => (1, &["--workspace"]),
        ["get" | "pause" | "resume" | "archive" | "delete", ..] => (2, &[]),
        ["member", "add", ..] => (4, &["--role", "--orchestrator"]),
        ["member", "remove" | "unbind", ..] => (4, &[]),
        ["member", "bind", ..] => (5, &[]),
        ["member", "grant", ..] => (4, &["--revoke"]),
        ["task", "list", ..] => (3, &["--ready"]),
        ["task", "create", ..] => (4, &["--owner", "--root", "--depends-on", "--key"]),
        ["task", "claim" | "start" | "submit" | "verify" | "fail", ..] => (
            4,
            &[
                "--revision",
                "--epoch",
                "--reason",
                "--lease-ms",
                "--evidence",
                "--key",
            ],
        ),
        ["post", ..] => (3, &["--root", "--key"]),
        ["ack", ..] => (3, &[]),
        ["events", ..] => (2, &["--after", "--limit"]),
        ["memory", "put", ..] => (
            4,
            &["--record", "--revision", "--summary", "--body", "--tags"],
        ),
        ["memory", "search", ..] => (4, &["--limit"]),
        ["memory", "get" | "accept" | "delete", ..] => (4, &[]),
        ["allowance", "extend", ..] => (5, &[]),
        ["task" | "member" | "memory" | "allowance"] if args.has("--help") => (1, &[]),
        _ => return Err(format!("unknown room command: {}", words.join(" "))),
    };
    if words.len() > count {
        return Err(format!("unexpected argument {:?}", words[count]));
    }
    if words.len() < count && !args.has("--help") {
        return Err(format!(
            "missing argument for room {} (expected {count} positional arguments, got {})",
            words.join(" "),
            words.len()
        ));
    }
    for flag in args.flags.keys() {
        // --as-agent is the documented global caller marker; read-only
        // methods keep their existing host/agent behavior.
        if !matches!(flag.as_str(), "--as-agent" | "--help") && !allowed.contains(&flag.as_str()) {
            return Err(format!(
                "option {flag} is not valid for room {}",
                words.iter().take(2).copied().collect::<Vec<_>>().join(" ")
            ));
        }
    }
    Ok(())
}

fn flag_value(args: &RoomArgs, name: &str) -> Option<String> {
    args.flags
        .get(name)
        .and_then(|values| values.first())
        .cloned()
}

/// Reads repeatable proof references after syntax validation.
fn evidence_from_flags(args: &RoomArgs) -> Vec<RoomEvidenceRefValue> {
    args.flags
        .get("--evidence")
        .into_iter()
        .flatten()
        .map(|value| {
            let mut parts = value.splitn(3, ':');
            let kind = match parts.next() {
                Some("raw_pty" | "raw") => RoomEvidenceKindValue::RawPty,
                Some("transcript") => RoomEvidenceKindValue::Transcript,
                Some("file") => RoomEvidenceKindValue::File,
                _ => RoomEvidenceKindValue::Command,
            };
            RoomEvidenceRefValue {
                kind,
                handle: parts.next().unwrap_or_default().into(),
                digest: parts.next().unwrap_or_default().into(),
                artifact_version: None,
            }
        })
        .collect()
}

pub(crate) fn run_room_command(raw_args: &[String]) -> std::io::Result<i32> {
    let args = match parse_args(raw_args) {
        Ok(args) => args,
        Err(error) => {
            eprintln!(
                "error: {error}\nusage: {} room <command> ... (see `{} room --help`)",
                crate::EXECUTABLE_NAME,
                crate::EXECUTABLE_NAME
            );
            return Ok(2);
        }
    };
    if args.has("--help") {
        print_room_help();
        return Ok(0);
    }
    let positional = &args.positional;
    let caller_pane_id = agent_caller(&args);

    let method = match positional
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["create", workspace_id, name] => Method::RoomCreate(RoomCreateParams {
            workspace_id: (*workspace_id).to_string(),
            name: (*name).to_string(),
            objective: flag_value(&args, "--objective").unwrap_or_default(),
        }),
        ["list"] => Method::RoomList(RoomListParams {
            workspace_id: flag_value(&args, "--workspace"),
        }),
        ["get", room_id] => Method::RoomGet(RoomTargetParams {
            room_id: (*room_id).to_string(),
        }),
        ["pause", room_id] => Method::RoomSetLifecycle(RoomLifecycleParams {
            room_id: (*room_id).to_string(),
            lifecycle: RoomLifecycleValue::Paused,
        }),
        ["resume", room_id] => Method::RoomSetLifecycle(RoomLifecycleParams {
            room_id: (*room_id).to_string(),
            lifecycle: RoomLifecycleValue::Active,
        }),
        ["archive", room_id] => Method::RoomSetLifecycle(RoomLifecycleParams {
            room_id: (*room_id).to_string(),
            lifecycle: RoomLifecycleValue::Archived,
        }),
        ["delete", room_id] => Method::RoomDelete(RoomTargetParams {
            room_id: (*room_id).to_string(),
        }),
        ["member", "add", room_id, handle] => Method::RoomMemberAdd(RoomMemberAddParams {
            room_id: (*room_id).to_string(),
            handle: (*handle).to_string(),
            role: flag_value(&args, "--role"),
            orchestrator: args.has("--orchestrator"),
        }),
        ["member", "remove", room_id, member_id] => {
            Method::RoomMemberRemove(RoomMemberTargetParams {
                room_id: (*room_id).to_string(),
                member_id: (*member_id).to_string(),
            })
        }
        ["member", "bind", room_id, member_id, target] => {
            Method::RoomMemberBind(RoomMemberBindParams {
                room_id: (*room_id).to_string(),
                member_id: (*member_id).to_string(),
                target: Some((*target).to_string()),
            })
        }
        ["member", "unbind", room_id, member_id] => Method::RoomMemberBind(RoomMemberBindParams {
            room_id: (*room_id).to_string(),
            member_id: (*member_id).to_string(),
            target: None,
        }),
        ["member", "grant", room_id, member_id] => Method::RoomMemberGrant(RoomMemberGrantParams {
            room_id: (*room_id).to_string(),
            member_id: (*member_id).to_string(),
            may_broadcast: !args.has("--revoke"),
            caller_pane_id,
        }),
        ["task", "list", room_id] => Method::RoomTasks(RoomTaskListParams {
            room_id: (*room_id).to_string(),
            ready_only: args.has("--ready"),
        }),
        ["task", "create", room_id, title] => Method::RoomTaskCreate(RoomTaskCreateParams {
            room_id: (*room_id).to_string(),
            title: (*title).to_string(),
            owner_member_id: flag_value(&args, "--owner").unwrap_or_default(),
            root_id: flag_value(&args, "--root"),
            depends_on: flag_value(&args, "--depends-on")
                .map(|value| {
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            client_nonce: flag_value(&args, "--key"),
            caller_pane_id,
        }),
        ["task", command @ ("claim" | "start" | "submit" | "verify" | "fail"), room_id, task_id] => {
            let Some(expected_revision) =
                flag_value(&args, "--revision").and_then(|value| value.parse::<u64>().ok())
            else {
                eprintln!(
                    "room task {command} needs --revision N, the revision you read; it is refused rather than applied if the task moved since"
                );
                return Ok(2);
            };
            let params = RoomTaskCommandParams {
                room_id: (*room_id).to_string(),
                task_id: (*task_id).to_string(),
                expected_revision,
                epoch: flag_value(&args, "--epoch").and_then(|value| value.parse().ok()),
                reason: flag_value(&args, "--reason"),
                lease_ms: flag_value(&args, "--lease-ms").and_then(|value| value.parse().ok()),
                evidence: evidence_from_flags(&args),
                client_nonce: flag_value(&args, "--key"),
                caller_pane_id,
            };
            match *command {
                "claim" => Method::RoomTaskClaim(params),
                "start" => Method::RoomTaskStart(params),
                "submit" => Method::RoomTaskSubmit(params),
                "verify" => Method::RoomTaskVerify(params),
                _ => Method::RoomTaskFail(params),
            }
        }
        ["post", room_id, body] => Method::RoomPost(RoomPostParams {
            room_id: (*room_id).to_string(),
            body: (*body).to_string(),
            caller_pane_id,
            recipients: Vec::new(),
            root_id: flag_value(&args, "--root"),
            client_nonce: flag_value(&args, "--key"),
        }),
        ["ack", room_id, event_id] => {
            let Some(caller_pane_id) = caller_pane_id else {
                eprintln!("room ack must be called from a seated agent with --as-agent");
                return Ok(2);
            };
            Method::RoomAck(RoomDeliveryAckParams {
                room_id: (*room_id).to_string(),
                event_id: (*event_id).to_string(),
                caller_pane_id,
            })
        }
        ["events", room_id] => Method::RoomEvents(RoomEventListParams {
            room_id: (*room_id).to_string(),
            after_sequence: flag_value(&args, "--after")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            limit: flag_value(&args, "--limit").and_then(|v| v.parse().ok()),
        }),
        ["memory", "put", room_id, title] => Method::RoomMemoryPut(RoomMemoryPutParams {
            room_id: (*room_id).to_string(),
            record_id: flag_value(&args, "--record"),
            expected_revision: flag_value(&args, "--revision").and_then(|v| v.parse().ok()),
            title: (*title).to_string(),
            summary: flag_value(&args, "--summary").unwrap_or_default(),
            body: flag_value(&args, "--body").unwrap_or_default(),
            tags: flag_value(&args, "--tags")
                .map(|v| v.split(',').map(|t| t.trim().to_string()).collect())
                .unwrap_or_default(),
            caller_pane_id,
        }),
        ["memory", "search", room_id, query] => Method::RoomMemorySearch(RoomMemorySearchParams {
            room_id: (*room_id).to_string(),
            query: (*query).to_string(),
            limit: flag_value(&args, "--limit").and_then(|v| v.parse().ok()),
        }),
        ["memory", "get", room_id, record_id] => Method::RoomMemoryGet(RoomMemoryTargetParams {
            room_id: (*room_id).to_string(),
            record_id: (*record_id).to_string(),
            caller_pane_id: None,
        }),
        ["memory", "delete", room_id, record_id] => {
            Method::RoomMemoryDelete(RoomMemoryTargetParams {
                room_id: (*room_id).to_string(),
                record_id: (*record_id).to_string(),
                caller_pane_id,
            })
        }
        ["memory", "accept", room_id, record_id] => {
            Method::RoomMemoryAccept(RoomMemoryTargetParams {
                room_id: (*room_id).to_string(),
                record_id: (*record_id).to_string(),
                caller_pane_id,
            })
        }
        ["allowance", "extend", room_id, root_id, additional] => {
            let Ok(additional) = additional.parse::<u32>() else {
                eprintln!("additional must be a positive whole number");
                return Ok(2);
            };
            Method::RoomAllowanceExtend(RoomAllowanceParams {
                room_id: (*room_id).to_string(),
                root_id: (*root_id).to_string(),
                additional,
            })
        }
        ["help"] | ["--help"] | ["-h"] | [] => {
            print_room_help();
            return Ok(0);
        }
        _ => {
            print_room_help();
            return Ok(2);
        }
    };

    super::print_response(&super::send_request(&Request {
        id: "cli:room".into(),
        method,
    })?)
}

fn print_room_help() {
    let name = crate::EXECUTABLE_NAME;
    eprintln!("{name} room commands:");
    eprintln!("  {name} room create <workspace_id> <name> [--objective TEXT]");
    eprintln!("  {name} room list [--workspace ID]");
    eprintln!("  {name} room get <room_id>");
    eprintln!("  {name} room pause|resume|archive|delete <room_id>");
    eprintln!("  {name} room member add <room_id> <handle> [--role TEXT] [--orchestrator]");
    eprintln!("  {name} room member remove <room_id> <member_id>");
    eprintln!("  {name} room member bind <room_id> <member_id> <agent-target>");
    eprintln!("  {name} room member unbind <room_id> <member_id>");
    eprintln!(
        "  {name} room member grant <room_id> <member_id> [--revoke] [--as-agent]   # allow @all"
    );
    eprintln!("  {name} room post <room_id> <body> [--root ID] [--key ID] [--as-agent]");
    eprintln!("  {name} room ack <room_id> <event_id> --as-agent");
    eprintln!("  {name} room events <room_id> [--after SEQ] [--limit N]");
    eprintln!(
        "  {name} room memory put <room_id> <title> [--summary TEXT] [--body TEXT] [--tags a,b] [--record ID --revision N] [--as-agent]"
    );
    eprintln!("  {name} room memory search <room_id> <query> [--limit N]");
    eprintln!("  {name} room memory get|accept|delete <room_id> <record_id> [--as-agent]");
    eprintln!("  {name} room allowance extend <room_id> <root_id> <additional>");
    eprintln!("  {name} room task list <room_id> [--ready]");
    eprintln!(
        "  {name} room task create <room_id> <title> --owner MEMBER [--root ID] [--depends-on A,B]"
    );
    eprintln!("  {name} room task claim|start|submit|verify|fail <room_id> <task_id> --revision N");
    eprintln!("    [--epoch N] [--reason TEXT] [--lease-ms N] [--evidence kind:handle:digest]");
    eprintln!();
    eprintln!("  Mention members as @handle inside a post body to address them.");
    eprintln!("  --key makes a post safe to retry: the same key returns the first event");
    eprintln!("  instead of posting again and waking every recipient a second time.");
    eprintln!("  @all addresses every seat in the room, except your own when posting as an agent.");
    eprintln!("  Handles are matched without regard to case: @Codex and @codex are one seat.");
    eprintln!("  Only addressed members are activated; everyone else can read it later.");
    eprintln!("  Mentions inside code fences, quotes, or backticks are inert.");
    eprintln!("  --as-agent acts as your own seat instead of as the host.");
    eprintln!("  A member may accept a peer's record, but never its own.");
    eprintln!("  Options are checked per command. Use --flag=VALUE for text starting");
    eprintln!("  with '-', or -- before positional text that starts with '-'.");
    eprintln!();
    eprintln!("  Tasks: a task can be claimed once every dependency is *verified*;");
    eprintln!("  submitted is not enough. `claimable` and `waiting_on` in a listing show");
    eprintln!("  this; `state` is only the lifecycle. Failed tasks stay claimable so the");
    eprintln!("  work can be retried. Any member except the task's owner, or the host, may");
    eprintln!("  verify it. --evidence needs all three parts, e.g. test:e2e-run:3f9c2a1d.");
    eprintln!("  Only the task's owner or the host may fail it.");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn a_flag_value_is_not_mistaken_for_a_positional_argument() {
        // Regression: an objective containing spaces used to survive as a
        // fourth positional and break the `create` match.
        let parsed = parse_args(&args(&[
            "create",
            "w1",
            "Team",
            "--objective",
            "Improve onboarding",
        ]))
        .expect("valid arguments");
        assert_eq!(parsed.positional, vec!["create", "w1", "Team"]);
    }

    #[test]
    fn boolean_flags_and_inline_values_consume_nothing_extra() {
        let parsed = parse_args(&args(&[
            "member",
            "add",
            "room_1",
            "orchestrator",
            "--orchestrator",
            "--role=lead",
        ]))
        .expect("valid arguments");
        assert_eq!(
            parsed.positional,
            vec!["member", "add", "room_1", "orchestrator"]
        );
    }

    #[test]
    fn flag_values_read_both_spellings() {
        let a = parse_args(&args(&["list", "--workspace", "w1"])).expect("separate");
        assert_eq!(flag_value(&a, "--workspace").as_deref(), Some("w1"));
        let b = parse_args(&args(&["list", "--workspace=w2"])).expect("inline");
        assert_eq!(flag_value(&b, "--workspace").as_deref(), Some("w2"));
        assert_eq!(flag_value(&b, "--missing"), None);
    }

    #[test]
    fn every_value_flag_the_commands_read_is_declared() {
        let source = include_str!("room.rs");
        for (index, _) in source.match_indices("flag_value(&args, \"") {
            let rest = &source[index + "flag_value(&args, \"".len()..];
            let flag = &rest[..rest.find('"').expect("flag literal is closed")];
            assert!(VALUE_FLAGS.contains(&flag), "undeclared value flag {flag}");
        }
    }

    #[test]
    fn a_post_keeps_its_body_when_a_retry_key_is_given() {
        let parsed = parse_args(&args(&[
            "post",
            "room_1",
            "@Codex hello",
            "--key",
            "demo-1",
            "--root",
            "evt_1",
        ]))
        .expect("valid arguments");
        assert_eq!(parsed.positional, vec!["post", "room_1", "@Codex hello"]);
    }

    #[test]
    fn unknown_missing_and_misplaced_options_are_errors_before_dispatch() {
        for (input, bad) in [
            (
                vec!["task", "create", "room_1", "title", "--depends-on task_2"],
                "--depends-on task_2",
            ),
            (vec!["list", "--typo"], "--typo"),
            (vec!["list", "--workspace"], "--workspace"),
            (vec!["list", "--workspace", "-h"], "--workspace"),
            (vec!["list", "--workspace", "--as-agent"], "--workspace"),
            (
                vec!["task", "create", "room_1", "title", "--depends-on="],
                "--depends-on",
            ),
            (vec!["get", "room_1", "--workspace=w1"], "--workspace"),
            (vec!["task", "list", "room_1", "--ready=true"], "--ready"),
            (vec!["post", "room_1", "hi", "--key=a", "--key=b"], "--key"),
        ] {
            let error = parse_args(&args(&input)).expect_err("malformed command");
            assert!(error.contains(bad), "{input:?}: {error}");
        }
    }

    #[test]
    fn dependency_values_require_nonempty_task_ids() {
        for value in [
            "",
            "task_",
            "room_1",
            "task_xyz",
            "task_1,",
            "task_1,,task_2",
            "task_1 task_2",
        ] {
            assert!(
                parse_args(&args(&[
                    "task",
                    "create",
                    "room_1",
                    "title",
                    "--depends-on",
                    value
                ]))
                .is_err(),
                "{value:?}"
            );
        }
        for spelling in [
            vec!["--depends-on", "task_1, task_2a"],
            vec!["--depends-on=task_1, task_2a"],
        ] {
            let mut input = vec!["task", "create", "room_1", "title"];
            input.extend(spelling);
            let parsed = parse_args(&args(&input)).expect("valid dependency list");
            assert_eq!(
                flag_value(&parsed, "--depends-on").as_deref(),
                Some("task_1, task_2a")
            );
        }
    }

    #[test]
    fn invalid_numeric_values_and_incomplete_evidence_are_not_silently_defaulted() {
        for (flag, value) in [
            ("--revision", "NaN"),
            ("--epoch", "-1"),
            ("--lease-ms", "18446744073709551616"),
            ("--evidence", "file:report"),
            ("--evidence", "file:report:"),
        ] {
            assert!(
                parse_args(&args(&["task", "submit", "room_1", "task_1", flag, value])).is_err()
            );
        }
        for (flag, value) in [("--after", "no"), ("--limit", "4294967296")] {
            assert!(parse_args(&args(&["events", "room_1", flag, value])).is_err());
        }
    }

    #[test]
    fn values_and_literal_positionals_never_become_actor_flags() {
        let parsed = parse_args(&args(&[
            "memory",
            "put",
            "room_1",
            "title",
            "--body=--as-agent",
        ]))
        .expect("inline text");
        assert_eq!(flag_value(&parsed, "--body").as_deref(), Some("--as-agent"));
        assert!(!parsed.has("--as-agent"));
        let parsed =
            parse_args(&args(&["post", "room_1", "--", "--as-agent"])).expect("literal body");
        assert_eq!(parsed.positional, ["post", "room_1", "--as-agent"]);
        assert!(!parsed.has("--as-agent"));
    }

    #[test]
    fn repeatable_evidence_preserves_both_spellings_and_all_proofs() {
        let parsed = parse_args(&args(&[
            "task",
            "submit",
            "room_1",
            "task_1",
            "--revision=3",
            "--evidence",
            "file:/tmp/report:abc",
            "--evidence=test:e2e:def",
        ]))
        .expect("proofs");
        let evidence = evidence_from_flags(&parsed);
        assert_eq!(evidence.len(), 2);
        assert_eq!(evidence[0].handle, "/tmp/report");
        assert_eq!(evidence[0].digest, "abc");
        assert_eq!(evidence[1].handle, "e2e");
        assert_eq!(evidence[1].digest, "def");
    }

    #[test]
    fn every_command_rejects_surplus_positionals_and_unknown_flags() {
        for input in [
            vec!["create", "w1", "Team"],
            vec!["list"],
            vec!["get", "room_1"],
            vec!["pause", "room_1"],
            vec!["resume", "room_1"],
            vec!["archive", "room_1"],
            vec!["delete", "room_1"],
            vec!["member", "add", "room_1", "worker"],
            vec!["member", "remove", "room_1", "seat_1"],
            vec!["member", "bind", "room_1", "seat_1", "w1:p1"],
            vec!["member", "unbind", "room_1", "seat_1"],
            vec!["member", "grant", "room_1", "seat_1"],
            vec!["task", "list", "room_1"],
            vec!["task", "create", "room_1", "title"],
            vec!["task", "claim", "room_1", "task_1"],
            vec!["task", "start", "room_1", "task_1"],
            vec!["task", "submit", "room_1", "task_1"],
            vec!["task", "verify", "room_1", "task_1"],
            vec!["task", "fail", "room_1", "task_1"],
            vec!["post", "room_1", "hi"],
            vec!["ack", "room_1", "evt_1"],
            vec!["events", "room_1"],
            vec!["memory", "put", "room_1", "title"],
            vec!["memory", "search", "room_1", "query"],
            vec!["memory", "get", "room_1", "rec_1"],
            vec!["memory", "accept", "room_1", "rec_1"],
            vec!["memory", "delete", "room_1", "rec_1"],
            vec!["allowance", "extend", "room_1", "evt_1", "2"],
            vec!["help"],
        ] {
            parse_args(&args(&input)).expect("documented command shape");
            for bad in ["surplus", "--unknown"] {
                let mut extra = input.clone();
                extra.push(bad);
                assert!(parse_args(&args(&extra))
                    .expect_err("extra argument")
                    .contains(bad));
            }
        }
        assert!(parse_args(&args(&["get"]))
            .expect_err("missing room")
            .contains("missing argument"));
        for input in [
            vec!["--help"],
            vec!["task", "--help"],
            vec!["task", "create", "--help"],
        ] {
            parse_args(&args(&input)).expect("help without required positionals");
        }
    }

    #[test]
    fn acting_as_an_agent_is_opt_in() {
        // Without the flag the caller is the host, even inside a managed pane.
        assert!(
            agent_caller(&parse_args(&args(&["post", "room_1", "hi"])).expect("post")).is_none()
        );
    }
}
