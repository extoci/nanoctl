//! Keyframe datagrams captured through the production UDP send helper.
//! Baseline traces use master 056620d271dbaf0f793dabc9029f75b072d4811a,
//! its real VideoRecovery/VideoReassembler, and its 10 ms maintenance call site.
//! Decoder output below models callbacks. These tests do not run native codecs.
use super::*;

const PLAYBACK_GRACE_MS: Option<u64> = Some(2500);
const CASES: &[&str] = &[
    "startup_total_loss",
    "startup_fault",
    "submitted_without_output",
    "partial_keyframe",
    "cold_output_at_7600",
    "startup_suppression",
    "playback_stall",
    "playback_fault",
    "playback_progress_reset",
    "playback_encoded_without_output",
    "playback_suppression",
];

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Trace {
    packets: Vec<(u64, String)>,
    reconnect_ms: Option<u64>,
}

#[derive(serde::Deserialize)]
struct Baseline {
    source: String,
    keyframe_packet: String,
    traces: std::collections::BTreeMap<String, BaselineSchedule>,
}

#[derive(serde::Deserialize)]
struct BaselineSchedule {
    sent_ms: Vec<u64>,
    reconnect_ms: Option<u64>,
}

fn baseline() -> std::collections::BTreeMap<String, Trace> {
    let baseline: Baseline =
        serde_json::from_str(include_str!("session_recovery_baseline.json")).unwrap();
    assert_eq!(baseline.source, "056620d271dbaf0f793dabc9029f75b072d4811a");
    baseline
        .traces
        .into_iter()
        .map(|(case, schedule)| {
            (
                case,
                Trace {
                    packets: schedule
                        .sent_ms
                        .into_iter()
                        .map(|ms| (ms, baseline.keyframe_packet.clone()))
                        .collect(),
                    reconnect_ms: schedule.reconnect_ms,
                },
            )
        })
        .collect()
}

fn encoded_keyframe(seq: u32) -> Vec<u8> {
    let mut packet = seq.to_le_bytes().to_vec();
    packet.extend_from_slice(&[1, b'K']);
    packet
}

fn partial_keyframe(seq: u32) -> Vec<u8> {
    let mut packet = seq.to_le_bytes().to_vec();
    packet.extend_from_slice(&[3, 0, 0, 2, 0, b'K']);
    packet
}

async fn capture(
    actions: VideoActions,
    ms: u64,
    sender: &UdpSocket,
    receiver: &UdpSocket,
    trace: &mut Trace,
) {
    for action in actions {
        if matches!(action, VideoAction::RequestKeyframe) {
            send_keyframe_request(sender, 0x0807_0605_0403_0201)
                .await
                .unwrap();
            let mut datagram = [0; 128];
            let len = tokio::time::timeout(Duration::from_secs(1), receiver.recv(&mut datagram))
                .await
                .unwrap()
                .unwrap();
            trace.packets.push((
                ms,
                datagram[..len].iter().map(|b| format!("{b:02x}")).collect(),
            ));
        }
    }
}

async fn trace_scenario(case: &str) -> Trace {
    let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    sender
        .connect(receiver.local_addr().unwrap())
        .await
        .unwrap();
    let t0 = Instant::now();
    let mut recovery = VideoRecovery::new(t0);
    let mut video = VideoReassembler::new(true);
    let mut output = DecoderOutput::default();
    let mut rtt = RttTracker::new(t0);
    let mut trace = Trace {
        packets: Vec::new(),
        reconnect_ms: None,
    };
    capture(video.begin(t0), 0, &sender, &receiver, &mut trace).await;
    let stop = if case == "cold_output_at_7600" {
        8000
    } else {
        10000
    };
    for ms in (10..=stop).step_by(10) {
        let now = t0 + Duration::from_millis(ms);
        if ms % 250 == 0 {
            assert!(rtt.record_pong(ms - 20, now).is_some());
        }
        if ms == 10
            && matches!(
                case,
                "startup_fault" | "submitted_without_output" | "cold_output_at_7600"
            )
        {
            capture(
                video.receive(&encoded_keyframe(1), now),
                ms,
                &sender,
                &receiver,
                &mut trace,
            )
            .await;
        }
        let first_output = case.starts_with("playback_") && ms == 100;
        let later_output = case == "cold_output_at_7600" && ms == 7600
            || case == "playback_progress_reset" && ms == 1800;
        if first_output || later_output {
            capture(
                video.receive(&encoded_keyframe(ms as u32 + 100), now),
                ms,
                &sender,
                &receiver,
                &mut trace,
            )
            .await;
            output.last_frame = Some(now);
            output.frames += 1;
            output.fault = false;
        }
        let fault = case == "startup_fault"
            || matches!(
                case,
                "playback_fault" | "playback_encoded_without_output" | "playback_suppression"
            ) && ms >= 110
            || case == "playback_progress_reset" && (110..1800).contains(&ms);
        if fault {
            output.fault = true;
            // Submission errors can request a keyframe between maintenance ticks.
            if ms == 10 || ms == 110 {
                capture(
                    video.on_decoder_fault(now),
                    ms,
                    &sender,
                    &receiver,
                    &mut trace,
                )
                .await;
            }
        }
        let partial = case == "partial_keyframe" && ms == 100
            || case == "startup_suppression" && ms % 100 == 0
            || case == "playback_suppression" && ms >= 200 && ms % 100 == 0;
        if partial {
            capture(
                video.receive(&partial_keyframe(ms as u32 + 200), now),
                ms,
                &sender,
                &receiver,
                &mut trace,
            )
            .await;
        }
        if case == "playback_encoded_without_output" && ms == 4000 {
            capture(
                video.receive(&encoded_keyframe(10000), now),
                ms,
                &sender,
                &receiver,
                &mut trace,
            )
            .await;
        }
        let (decision, actions) = recovery.maintain(&mut video, &mut output, now);
        capture(actions, ms, &sender, &receiver, &mut trace).await;
        assert!(video.recovery_requests <= 8, "{case}: shared request limit");
        if first_output || later_output {
            assert_eq!(
                video.recovery_requests, 0,
                "{case}: only decoded output resets the budget"
            );
            assert!(!recovery.fault);
        }
        if decision == RecoveryAction::Reconnect {
            trace.reconnect_ms = Some(ms);
            break;
        }
    }
    trace
}

#[tokio::test]
async fn startup_wire_requests_and_first_output_allowance_match_master() {
    let baseline = baseline();
    for case in &CASES[..4] {
        let actual = trace_scenario(case).await;
        assert_eq!(actual, baseline[*case], "{case}");
    }
    let total_loss = &baseline["startup_total_loss"];
    assert_eq!(
        total_loss.packets.iter().map(|p| p.0).collect::<Vec<_>>(),
        vec![0, 400, 800, 1200, 1600, 2000, 2400, 2800]
    );
    assert_eq!(total_loss.reconnect_ms, Some(8000));
    assert_eq!(baseline["cold_output_at_7600"].reconnect_ms, None);
}

#[tokio::test]
async fn cold_valid_output_survives_an_exhausted_request_budget() {
    let actual = trace_scenario("cold_output_at_7600").await;
    assert_eq!(actual, baseline()["cold_output_at_7600"]);
    assert_eq!(
        actual.reconnect_ms, None,
        "first decoded output at 7.6 seconds must survive"
    );
}

#[tokio::test]
async fn suppressed_outer_attempts_do_not_spend_the_wire_budget() {
    let baseline = baseline();
    for case in ["startup_suppression", "playback_suppression"] {
        let actual = trace_scenario(case).await;
        let old = &baseline[case];
        assert!(
            actual.packets.len() >= old.packets.len(),
            "{case}: baseline request opportunities must remain available"
        );
        assert_eq!(
            &actual.packets[..old.packets.len()],
            old.packets.as_slice(),
            "{case}: preserve baseline retry opportunities"
        );
        assert!(
            actual.packets.len() > old.packets.len(),
            "{case}: suppressed intents must not exhaust the real request budget"
        );
        assert_eq!(
            actual.reconnect_ms, old.reconnect_ms,
            "{case}: progress still gets the full deadline"
        );
    }
}

#[tokio::test]
async fn playback_wire_opportunities_and_progress_resets_match_master() {
    let baseline = baseline();
    for case in [
        "playback_stall",
        "playback_fault",
        "playback_progress_reset",
        "playback_encoded_without_output",
    ] {
        let actual = trace_scenario(case).await;
        let old = &baseline[case];
        assert_eq!(
            actual.packets, old.packets,
            "{case}: preserve every baseline datagram and its send time"
        );
        let grace = PLAYBACK_GRACE_MS
            .filter(|_| matches!(case, "playback_fault" | "playback_encoded_without_output"));
        let expected = grace.map_or(old.reconnect_ms, |grace| {
            Some((actual.packets.last().unwrap().0 + grace).min(old.reconnect_ms.unwrap()))
        });
        assert_eq!(actual.reconnect_ms, expected, "{case}");
    }
}

#[tokio::test]
async fn cooldown_and_initial_requests_share_one_counter() {
    let t0 = Instant::now();
    let mut video = VideoReassembler::new(true);
    let mut recovery = VideoRecovery::new(t0);
    let mut output = DecoderOutput {
        fault: true,
        ..Default::default()
    };
    assert_eq!(video.begin(t0).len(), 1);
    assert_eq!(video.recovery_requests, 1);
    for ms in (10..400).step_by(10) {
        let (_, actions) =
            recovery.maintain(&mut video, &mut output, t0 + Duration::from_millis(ms));
        assert!(actions.is_empty());
        assert_eq!(video.recovery_requests, 1);
    }
    let (_, actions) = recovery.maintain(&mut video, &mut output, t0 + Duration::from_millis(400));
    assert_eq!(actions.len(), 1);
    assert_eq!(video.recovery_requests, 2);
}

#[tokio::test]
async fn negotiated_startup_and_resume_preserve_wire_budget_and_cold_output() {
    for resumed in [false, true] {
        for decoded_at in [None, Some(7600)] {
            let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            sender
                .connect(receiver.local_addr().unwrap())
                .await
                .unwrap();
            let t0 = Instant::now();
            let mut video = VideoReassembler::new(true);
            let mut recovery = VideoRecovery::new(t0);
            let mut output = DecoderOutput::default();
            let mut trace = Trace {
                packets: Vec::new(),
                reconnect_ms: None,
            };
            if should_request_startup_keyframe(UDP_CAP_CONNECTED_KEYFRAME, resumed) {
                capture(video.begin(t0), 0, &sender, &receiver, &mut trace).await;
            } else {
                video.defer_startup_keyframe(t0);
                assert_eq!(video.recovery_requests, 0);
                assert_eq!(video.last_recovery_request, None);
            }
            for ms in (10..=8000).step_by(10) {
                let now = t0 + Duration::from_millis(ms);
                if decoded_at == Some(ms) {
                    capture(
                        video.receive(&encoded_keyframe(1), now),
                        ms,
                        &sender,
                        &receiver,
                        &mut trace,
                    )
                    .await;
                    output.last_frame = Some(now);
                    output.frames += 1;
                }
                let (decision, actions) = recovery.maintain(&mut video, &mut output, now);
                capture(actions, ms, &sender, &receiver, &mut trace).await;
                if decoded_at.is_none_or(|at| ms < at) {
                    assert_eq!(usize::from(video.recovery_requests), trace.packets.len());
                } else {
                    assert_eq!(video.recovery_requests, 0);
                }
                if decision == RecoveryAction::Reconnect {
                    trace.reconnect_ms = Some(ms);
                    break;
                }
            }
            let first = if resumed { 0 } else { 750 };
            let expected: Vec<_> = (0..8).map(|i| first + i * 400).collect();
            assert_eq!(
                trace.packets.iter().map(|p| p.0).collect::<Vec<_>>(),
                expected
            );
            let expected_bytes = &baseline()["startup_total_loss"].packets[0].1;
            assert!(trace.packets.iter().all(|p| &p.1 == expected_bytes));
            assert_eq!(trace.reconnect_ms, decoded_at.is_none().then_some(8000));
        }
    }
}

#[tokio::test]
async fn negotiated_fault_recovery_counts_emissions_and_only_decoded_progress() {
    for playback in [false, true] {
        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        sender
            .connect(receiver.local_addr().unwrap())
            .await
            .unwrap();
        let t0 = Instant::now();
        let mut video = VideoReassembler::new(true);
        video.defer_startup_keyframe(t0);
        let mut recovery = VideoRecovery::new(t0);
        let mut output = DecoderOutput::default();
        let mut trace = Trace {
            packets: Vec::new(),
            reconnect_ms: None,
        };
        let first = if playback { 110 } else { 10 };
        for ms in (10..=8000).step_by(10) {
            let now = t0 + Duration::from_millis(ms);
            if playback && ms == 100 {
                capture(
                    video.receive(&encoded_keyframe(1), now),
                    ms,
                    &sender,
                    &receiver,
                    &mut trace,
                )
                .await;
                output.last_frame = Some(now);
                output.frames += 1;
            }
            if ms >= first {
                output.fault = true;
            }
            if ms == 4000 {
                // Encoded receipt alone must neither clear the fault nor reset the budget.
                capture(
                    video.receive(&encoded_keyframe(2), now),
                    ms,
                    &sender,
                    &receiver,
                    &mut trace,
                )
                .await;
            }
            let (decision, actions) = recovery.maintain(&mut video, &mut output, now);
            capture(actions, ms, &sender, &receiver, &mut trace).await;
            assert_eq!(usize::from(video.recovery_requests), trace.packets.len());
            if decision == RecoveryAction::Reconnect {
                trace.reconnect_ms = Some(ms);
                break;
            }
        }
        let expected: Vec<_> = (0..8).map(|i| first + i * 400).collect();
        assert_eq!(
            trace.packets.iter().map(|p| p.0).collect::<Vec<_>>(),
            expected
        );
        let expected_bytes = &baseline()["startup_total_loss"].packets[0].1;
        assert!(trace.packets.iter().all(|p| &p.1 == expected_bytes));
        assert_eq!(trace.reconnect_ms, Some(if playback { 5410 } else { 8000 }));
    }
}
