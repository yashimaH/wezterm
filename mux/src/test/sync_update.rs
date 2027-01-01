use super::*;
use crate::{configuration, hold_timeout_from, poll_for_input, PollResult};
use std::io::Write;
use termwiz::escape::csi::{Cursor, Device, Keyboard, Mode, Window, CSI};

#[test]
fn a_synchronized_update_expires_after_the_configured_timeout() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(500);

    tx.write_all(BSU).unwrap();
    tx.write_all(b"hello").unwrap();

    assert!(
        wait_for(
            || contains_print(&pane.flattened_actions(), "hello"),
            Duration::from_secs(5)
        ),
        "expiring the hold should flush the buffered output"
    );

    tx.write_all(ESU).unwrap();
    tx.write_all(b"world").unwrap();
    assert!(wait_for(
        || contains_print(&pane.flattened_actions(), "world"),
        Duration::from_secs(5)
    ));

    stop_parser(tx, parser);
}

#[test]
fn repeating_the_set_sequence_does_not_leak_the_held_frame() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(60_000);

    tx.write_all(BSU).unwrap();
    tx.write_all(b"part one").unwrap();
    tx.write_all(BSU).unwrap();
    tx.write_all(b"part two").unwrap();
    tx.write_all(DA1_QUERY).unwrap();

    let da1 = Action::CSI(CSI::Device(Box::new(
        Device::RequestPrimaryDeviceAttributes,
    )));
    assert!(wait_for(
        || pane.flattened_actions().contains(&da1),
        Duration::from_secs(5)
    ));
    assert!(
        !contains_print(&pane.flattened_actions(), "part one"),
        "a repeated set of mode 2026 must not flush the frame held so far"
    );

    tx.write_all(ESU).unwrap();
    assert!(wait_for(
        || {
            let actions = pane.flattened_actions();
            contains_print(&actions, "part one") && contains_print(&actions, "part two")
        },
        Duration::from_secs(5)
    ));

    stop_parser(tx, parser);
}

#[test]
fn queries_pass_through_a_synchronized_update() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(60_000);

    tx.write_all(BSU).unwrap();
    tx.write_all(b"hello").unwrap();
    tx.write_all(DA1_QUERY).unwrap();
    tx.write_all(KITTY_QUERY).unwrap();

    let da1 = Action::CSI(CSI::Device(Box::new(
        Device::RequestPrimaryDeviceAttributes,
    )));
    let kitty = Action::CSI(CSI::Keyboard(Keyboard::QueryKittySupport));
    assert!(
        wait_for(
            || {
                let actions = pane.flattened_actions();
                actions.contains(&da1) && actions.contains(&kitty)
            },
            Duration::from_secs(5)
        ),
        "queries should be answered while the update is held, got {:?}",
        pane.flattened_actions()
    );
    assert!(
        pane.recorded_batches()
            .iter()
            .any(|batch| batch.as_slice() == [da1.clone()]),
        "a passed-through query must form its own batch, got {:?}",
        pane.recorded_batches()
    );
    assert!(
        !contains_print(&pane.flattened_actions(), "hello"),
        "held output must not leak out with the queries"
    );

    tx.write_all(ESU).unwrap();
    assert!(
        wait_for(
            || contains_print(&pane.flattened_actions(), "hello"),
            Duration::from_secs(5)
        ),
        "closing the update should flush the held output"
    );

    stop_parser(tx, parser);
}

#[test]
fn the_hold_timeout_is_clamped_to_ten_seconds() {
    let _guard = TEST_LOCK.lock();
    let hold_timeout_for = |ms| {
        let mut config = config::Config::default_config();
        config.mux_synchronized_output_timeout_ms = ms;
        config::use_this_configuration(config);
        hold_timeout_from(&configuration())
    };
    assert_eq!(hold_timeout_for(5_000), Duration::from_secs(5));
    assert_eq!(hold_timeout_for(10_001), Duration::from_secs(10));
    assert_eq!(hold_timeout_for(u64::MAX), Duration::from_secs(10));
}

#[test]
fn kitty_queries_wait_for_pending_stack_changes_and_screen_switches() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(60_000);

    let query = Action::CSI(CSI::Keyboard(Keyboard::QueryKittySupport));
    let da1 = Action::CSI(CSI::Device(Box::new(
        Device::RequestPrimaryDeviceAttributes,
    )));
    for change in [
        "\x1b[>1u",
        "\x1b[=0;1u",
        "\x1b[<u",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[?47h",
        "\x1b[?1047l",
    ] {
        let mut expected = termwiz::escape::parser::Parser::new().parse_as_vec(change.as_bytes());
        assert_eq!(expected.len(), 1);
        pane.batches.lock().clear();
        tx.write_all(BSU).unwrap();
        tx.write_all(change.as_bytes()).unwrap();
        tx.write_all(KITTY_QUERY).unwrap();
        // DA1 marks the point where the parser has seen the query.
        tx.write_all(DA1_QUERY).unwrap();
        assert!(wait_for(
            || pane.flattened_actions().contains(&da1),
            Duration::from_secs(5)
        ));
        assert!(
            !pane.flattened_actions().contains(&expected[0]),
            "state change escaped the held frame: {:?}",
            change
        );
        assert!(
            !pane.flattened_actions().contains(&query),
            "query overtook {:?}",
            change
        );

        tx.write_all(ESU).unwrap();
        assert!(wait_for(
            || pane.flattened_actions().contains(&query),
            Duration::from_secs(5)
        ));
        expected.push(query.clone());
        assert!(pane
            .flattened_actions()
            .windows(expected.len())
            .any(|w| w == expected));
    }

    stop_parser(tx, parser);
}

#[test]
fn full_reset_ends_a_synchronized_update() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(60_000);
    tx.write_all(BSU).unwrap();
    tx.write_all(b"old\x1bcnew").unwrap();
    tx.write_all(DA1_QUERY).unwrap();
    let da1 = Action::CSI(CSI::Device(Box::new(
        Device::RequestPrimaryDeviceAttributes,
    )));
    assert!(wait_for(
        || pane.flattened_actions().contains(&da1),
        Duration::from_secs(5)
    ));
    assert!(contains_print(&pane.flattened_actions(), "new"));
    stop_parser(tx, parser);
}

#[test]
fn decrqm_stays_held() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(60_000);

    let is_decrqm = |action: &Action| {
        matches!(
            action,
            Action::CSI(CSI::Mode(Mode::QueryDecPrivateMode(_) | Mode::QueryMode(_)))
        )
    };

    tx.write_all(BSU).unwrap();
    tx.write_all(b"\x1b[?25l").unwrap();
    tx.write_all(b"\x1b[?25$p").unwrap();
    tx.write_all(DA1_QUERY).unwrap();

    let da1 = Action::CSI(CSI::Device(Box::new(
        Device::RequestPrimaryDeviceAttributes,
    )));
    assert!(wait_for(
        || pane.flattened_actions().contains(&da1),
        Duration::from_secs(5)
    ));
    assert!(
        !pane.flattened_actions().iter().any(is_decrqm),
        "DECRQM depends on held mode changes, so it must wait for the update to close"
    );

    tx.write_all(ESU).unwrap();
    assert!(wait_for(
        || pane.flattened_actions().iter().any(is_decrqm),
        Duration::from_secs(5)
    ));

    stop_parser(tx, parser);
}

#[test]
fn cursor_position_reports_stay_held() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(60_000);

    tx.write_all(BSU).unwrap();
    tx.write_all(b"\x1b[6n").unwrap();
    tx.write_all(DA1_QUERY).unwrap();

    let da1 = Action::CSI(CSI::Device(Box::new(
        Device::RequestPrimaryDeviceAttributes,
    )));
    assert!(wait_for(
        || pane.flattened_actions().contains(&da1),
        Duration::from_secs(5)
    ));
    let cpr = Action::CSI(CSI::Cursor(Cursor::RequestActivePositionReport));
    assert!(
        !pane.flattened_actions().contains(&cpr),
        "CPR depends on the held actions, so it must wait for the update to close"
    );

    tx.write_all(ESU).unwrap();
    assert!(wait_for(
        || pane.flattened_actions().contains(&cpr),
        Duration::from_secs(5)
    ));

    stop_parser(tx, parser);
}

#[test]
fn window_size_reports_pass_through_but_the_title_report_stays_held() {
    let _guard = TEST_LOCK.lock();
    let (mut tx, pane, parser) = start_parser(60_000);

    tx.write_all(BSU).unwrap();
    tx.write_all(b"\x1b]2;new title\x07").unwrap();
    tx.write_all(b"\x1b[21t").unwrap();
    tx.write_all(b"\x1b[14t\x1b[16t\x1b[18t").unwrap();

    let size_reports = [
        Window::ReportTextAreaSizePixels,
        Window::ReportCellSizePixels,
        Window::ReportTextAreaSizeCells,
    ]
    .map(|report| Action::CSI(CSI::Window(Box::new(report))));
    let title_report = Action::CSI(CSI::Window(Box::new(Window::ReportWindowTitle)));

    assert!(
        wait_for(
            || {
                let actions = pane.flattened_actions();
                size_reports.iter().all(|report| actions.contains(report))
            },
            Duration::from_secs(5)
        ),
        "window size reports should be answered while the update is held, got {:?}",
        pane.flattened_actions()
    );
    assert!(
        !pane.flattened_actions().contains(&title_report),
        "the title report depends on the held title change, so it must wait for the update to close"
    );

    tx.write_all(ESU).unwrap();
    assert!(wait_for(
        || pane.flattened_actions().contains(&title_report),
        Duration::from_secs(5)
    ));

    stop_parser(tx, parser);
}

#[test]
fn poll_for_input_reports_ready_or_timed_out() {
    let (mut tx, rx) = socketpair().unwrap();

    let started = Instant::now();
    assert!(matches!(
        poll_for_input(&rx, started + Duration::from_millis(50)),
        PollResult::TimedOut
    ));
    assert!(started.elapsed() >= Duration::from_millis(40));

    tx.write_all(b"x").unwrap();
    assert!(matches!(
        poll_for_input(&rx, Instant::now() + Duration::from_secs(5)),
        PollResult::Ready
    ));

    assert!(matches!(poll_for_input(&rx, started), PollResult::TimedOut));
}

#[test]
fn poll_for_input_times_out_at_the_deadline_despite_pending_input() {
    let (mut tx, rx) = socketpair().unwrap();
    tx.write_all(b"x").unwrap();

    // Repeat because the outcome used to depend on the clock resolution
    for _ in 0..100 {
        assert!(matches!(
            poll_for_input(&rx, Instant::now()),
            PollResult::TimedOut
        ));
    }
}
