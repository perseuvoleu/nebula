//! Protocol-29 fixtures from findl 3c6621e; fields use positional MessagePack.
use nebula_core::ClientRequest;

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

    let reply = serde_json::json!({"HeartbeatStatus": {"req_id":41, "report":{
        "checkpoints":[], "errors":[], "pass_count":1, "last_pass_ms":123,
        "duration_ms":0, "last_trigger":"boot", "last_wake_ms":null,
        "network_state":null, "network_wait_ms":null, "sleep_duration_ms":null
    }}});
    let decoded: nebula_core::ServerEvent = serde_json::from_value(reply.clone()).unwrap();
    let wire = rmp_serde::to_vec(&decoded).unwrap();
    let decoded: nebula_core::ServerEvent = rmp_serde::from_slice(&wire).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), reply);
}
