//! Protocol-29 fixtures from findl 3c6621e; fields use positional MessagePack.
use nebula_core::ClientRequest;

nebula_core::isolate_test_git_env!();

#[test]
fn protocol29_requests_preserve_findl_wire_fields() {
    let fixtures: &[(&[u8], &str)] = &[
        (
            &[
                129, 171, 67, 114, 101, 97, 116, 101, 65, 103, 101, 110, 116, 153, 7, 161, 119,
                167, 102, 101, 97, 116, 117, 114, 101, 166, 119, 111, 114, 107, 101, 114, 165, 99,
                111, 100, 101, 120, 165, 109, 111, 100, 101, 108, 164, 104, 105, 103, 104, 195,
                164, 116, 97, 115, 107,
            ],
            r#"{"CreateAgent":{"req_id":7,"worktree":"w","expected_branch":"feature","name":"worker","kind":"codex","model":"model","effort":"high","auto_title":true,"prompt":"task"}}"#,
        ),
        (
            &[
                129, 177, 73, 110, 112, 117, 116, 65, 99, 107, 110, 111, 119, 108, 101, 100, 103,
                101, 100, 148, 7, 161, 97, 161, 112, 196, 3, 27, 91, 65,
            ],
            r#"{"InputAcknowledged":{"req_id":7,"id":"a","project":"p","data":[27,91,65]}}"#,
        ),
        (
            &[
                129, 180, 67, 104, 101, 99, 107, 87, 111, 114, 107, 116, 114, 101, 101, 82, 101,
                109, 111, 118, 97, 108, 149, 7, 161, 119, 167, 102, 101, 97, 116, 117, 114, 101,
                168, 47, 102, 105, 120, 116, 117, 114, 101, 194,
            ],
            r#"{"CheckWorktreeRemoval":{"req_id":7,"id":"w","branch":"feature","path":"/fixture","delete":false}}"#,
        ),
        (
            &[
                129, 177, 68, 101, 108, 101, 116, 101, 65, 103, 101, 110, 116, 83, 99, 111, 112,
                101, 100, 147, 7, 161, 97, 161, 112,
            ],
            r#"{"DeleteAgentScoped":{"req_id":7,"id":"a","project":"p"}}"#,
        ),
        (
            &[
                129, 181, 82, 101, 115, 111, 108, 118, 101, 66, 114, 97, 110, 99, 104, 67, 104,
                101, 99, 107, 111, 117, 116, 147, 7, 161, 112, 167, 102, 101, 97, 116, 117, 114,
                101,
            ],
            r#"{"ResolveBranchCheckout":{"req_id":7,"project":"p","branch":"feature"}}"#,
        ),
        (
            &[
                129, 174, 67, 114, 101, 97, 116, 101, 84, 101, 114, 109, 105, 110, 97, 108, 148, 7,
                161, 119, 167, 102, 101, 97, 116, 117, 114, 101, 165, 115, 104, 101, 108, 108,
            ],
            r#"{"CreateTerminal":{"req_id":7,"worktree":"w","expected_branch":"feature","name":"shell"}}"#,
        ),
    ];
    for (wire, json) in fixtures {
        let request: ClientRequest = rmp_serde::from_slice(wire).expect(json);
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::from_str::<serde_json::Value>(json).unwrap()
        );
        assert_eq!(rmp_serde::to_vec(&request).unwrap(), *wire);
    }
}

#[test]
fn create_agent_keeps_its_spawner_without_a_writer_claim() {
    let request = ClientRequest::CreateAgent {
        req_id: 7,
        worktree: nebula_core::WorktreeId("w".into()),
        expected_branch: None,
        name: "worker".into(),
        kind: nebula_core::AgentKind::Codex,
        model: None,
        effort: None,
        auto_title: true,
        prompt: None,
        writer: nebula_core::WriterClaim::Off,
        spawned_by: Some(nebula_core::AgentId("lead".into())),
        code_mode_off: false,
        card: None,
        role: None,
        dispatch: None,
        spawned_by_host: None,
        client_request_id: None,
    };
    let wire = rmp_serde::to_vec(&request).unwrap();
    let decoded: ClientRequest = rmp_serde::from_slice(&wire).unwrap();
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::to_value(&request).unwrap()
    );
}

#[test]
fn create_agent_client_request_id_preserves_unkeyed_bytes_and_round_trips() {
    let legacy = b"\x81\xabCreateAgent\x99\x07\xa1w\xc0\xa6worker\xa5codex\xc0\xc0\xc3\xc0";
    let unkeyed: ClientRequest = rmp_serde::from_slice(legacy).unwrap();
    assert_eq!(rmp_serde::to_vec(&unkeyed).unwrap(), legacy);
    let mut keyed = serde_json::to_value(unkeyed).unwrap();
    keyed["CreateAgent"]["client_request_id"] = "run-123".into();
    let request: ClientRequest = serde_json::from_value(keyed).unwrap();
    let bytes = rmp_serde::to_vec(&request).unwrap();
    let decoded: ClientRequest = rmp_serde::from_slice(&bytes).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap()["CreateAgent"]["client_request_id"],
        "run-123"
    );
}

#[test]
fn find_client_request_round_trips() {
    let json = serde_json::json!({"FindClientRequest": {"req_id": 7, "project": "p", "client_request_id": "run-123"}});
    let request: ClientRequest = serde_json::from_value(json.clone()).unwrap();
    let decoded: ClientRequest =
        rmp_serde::from_slice(&rmp_serde::to_vec(&request).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), json);
}

#[test]
fn heartbeat_status_round_trips_on_its_own_request() {
    let request = serde_json::json!({"GetHeartbeatStatus": {"req_id": 41}});
    let decoded: ClientRequest = serde_json::from_value(request.clone()).unwrap();
    let wire = rmp_serde::to_vec(&decoded).unwrap();
    let decoded: ClientRequest = rmp_serde::from_slice(&wire).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);

    let row = |state: serde_json::Value, action: serde_json::Value| {
        serde_json::json!({
            "path":"/r/.scratch/e/orchestration.md", "modified_ms":5, "effort":"e",
            "project":"r", "project_id":"p", "queue":"open", "session":"lead",
            "session_id":null, "state":state, "warnings":[], "idle_since_ms":null,
            "children_running":0, "last_action":action
        })
    };
    let reply = serde_json::json!({"HeartbeatStatus": {"req_id":41, "report":{
        "checkpoints":[
            row(serde_json::json!({"malformed":{"reason":"session not found"}}), serde_json::Value::Null),
            row("idle".into(), serde_json::json!({"at_ms":9, "kind":"api_nudge",
                "outcome":{"failed":{"reason":"pty gone"}}, "attempts":2})),
        ],
        "worker_actions":[{"session_id":"w", "session":"worker", "last_action": {
            "at_ms":10, "kind":"api_nudge", "outcome":{"partial":{"reason":"unconfirmed"}}, "attempts":1}}],
        "errors":[], "pass_count":1, "last_pass_ms":123,
        "duration_ms":0, "last_trigger":"boot", "last_wake_ms":null,
        "network_state":"unreachable", "network_wait_ms":null, "sleep_duration_ms":null,
        "acting":true
    }}});
    let decoded: nebula_core::ServerEvent = serde_json::from_value(reply.clone()).unwrap();
    let wire = rmp_serde::to_vec(&decoded).unwrap();
    let decoded: nebula_core::ServerEvent = rmp_serde::from_slice(&wire).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), reply);
}

#[test]
fn daemon_info_round_trips_on_its_own_request() {
    let request = serde_json::json!({"GetDaemonInfo": {"req_id": 7}});
    let decoded: ClientRequest = serde_json::from_value(request.clone()).unwrap();
    let decoded: ClientRequest =
        rmp_serde::from_slice(&rmp_serde::to_vec(&decoded).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    let reply = serde_json::json!({"DaemonInfo": {"req_id": 7, "info": {
        "daemon_build": "abc1234", "capabilities": ["parent_wake", "held_wakes"],
        "held_wakes": [{"lead_id": "lead", "child_id": "w", "child": "worker", "status": "finished",
            "project": null, "changed_at_ms": 8}]}}});
    let decoded: nebula_core::ServerEvent = serde_json::from_value(reply.clone()).unwrap();
    let decoded: nebula_core::ServerEvent =
        rmp_serde::from_slice(&rmp_serde::to_vec(&decoded).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), reply);
}

#[test]
fn silent_agents_round_trip_on_their_own_request() {
    let request = serde_json::json!({"GetSilentAgents": {"req_id": 9}});
    let decoded: ClientRequest = serde_json::from_value(request.clone()).unwrap();
    let decoded: ClientRequest =
        rmp_serde::from_slice(&rmp_serde::to_vec(&decoded).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    let reply = serde_json::json!({"SilentAgents": {"req_id": 9, "agents": [
        {"session_id": "a", "session": "worker", "since_ms": 5}]}});
    let decoded: nebula_core::ServerEvent = serde_json::from_value(reply.clone()).unwrap();
    let decoded: nebula_core::ServerEvent =
        rmp_serde::from_slice(&rmp_serde::to_vec(&decoded).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), reply);
}

#[test]
fn heartbeat_frames_from_a_daemon_without_trailing_fields_decode() {
    use nebula_core::heartbeat::{Checkpoint, HeartbeatReport};
    let report: HeartbeatReport = rmp_serde::from_slice(&rmp_serde::to_vec(&(3u64, 7u64)).unwrap())
        .expect("a shorter report keeps decoding");
    assert_eq!((report.pass_count, report.last_pass_ms), (3, Some(7)));
    let row: Checkpoint = rmp_serde::from_slice(&rmp_serde::to_vec(&("/x", 5u64)).unwrap())
        .expect("a shorter checkpoint keeps decoding");
    let row = serde_json::to_value(row).unwrap();
    assert_eq!(
        (&row["path"], &row["modified_ms"]),
        (&"/x".into(), &5.into())
    );
}

#[test]
fn a_report_from_a_daemon_that_does_not_act_decodes_as_not_acting() {
    use nebula_core::heartbeat::HeartbeatReport;
    let current = rmp_serde::to_vec(&HeartbeatReport {
        acting: true,
        ..HeartbeatReport::default()
    })
    .unwrap();
    let (fields, rest) = current.split_first().unwrap();
    let (tail, observed) = rest.split_at(rest.len() - 2);
    assert_eq!((*fields, observed), (0x9c, &[0x90, 0xc3][..]));
    let ticket09 = [&[0x9a][..], tail].concat();
    let report: HeartbeatReport = rmp_serde::from_slice(&ticket09).unwrap();
    assert!(!report.acting);
}

#[test]
fn hello_ok_keeps_its_wire_bytes() {
    let wire = b"\x81\xa7HelloOk\x92\x1d\xcd\x30\x39";
    let event = nebula_core::ServerEvent::HelloOk {
        protocol_version: 29,
        daemon_pid: 12345,
    };
    assert_eq!(rmp_serde::to_vec(&event).unwrap(), wire);
    let decoded: nebula_core::ServerEvent = rmp_serde::from_slice(wire).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::json!({"HelloOk": {"protocol_version": 29, "daemon_pid": 12345}})
    );
}
