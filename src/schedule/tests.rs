use super::*;

#[test]
fn quota_admission_preserves_schedule_and_manual_forces_both_views() {
    let mut schedule = Schedule::default();
    assert!(schedule.admit(View::Mine, false, true, true).is_some());
    let count = schedule.refresh;
    assert!(schedule.admit(View::Mine, false, true, true).is_none());
    assert_eq!(schedule.refresh, count);
    let due = schedule.admit(View::Mine, true, true, true).unwrap();
    assert!(due.includes(View::Mine) && due.includes(View::Reviews) && due.shipments());
    assert_eq!(schedule.refresh, count + 1);
    assert!(schedule.admit(View::Mine, false, false, true).is_some());
}

#[test]
fn shipment_age_tracks_fresh_mine_data_after_a_partial_refresh() {
    let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
    let mut schedule = Schedule::default();
    let first = schedule.next(View::Mine, false, true);
    schedule.record(
        first,
        RefreshFacts {
            mine_ok: true,
            reviews_ok: true,
            shipment_scan_ok: true,
            mine_data_updated: true,
        },
        start,
    );
    assert_eq!(schedule.shipments_age_note(start), None);

    let second = schedule.next(View::Mine, false, true);
    assert!(!second.shipments());
    let updated = start + chrono::TimeDelta::minutes(5);
    schedule.record(
        second,
        RefreshFacts {
            mine_ok: false,
            reviews_ok: true,
            shipment_scan_ok: false,
            mine_data_updated: true,
        },
        updated,
    );

    assert_eq!(schedule.mine.map(|fetched| fetched.refresh), Some(1));
    assert_eq!(schedule.mine_data.map(|fetched| fetched.refresh), Some(2));
    assert_eq!(
        schedule.shipments_age_note(updated).as_deref(),
        Some("updated 5m ago")
    );
    assert!(
        schedule.next(View::Mine, false, true).shipments(),
        "a failed Mine section must not stop the every-second-refresh cadence"
    );
}

#[test]
fn failed_view_keeps_its_age_and_is_retried() {
    let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
    let at = |tick: i64| start + chrono::TimeDelta::minutes(5 * tick);
    let mut schedule = Schedule::default();
    for tick in 1..=2 {
        let due = schedule.next(View::Mine, false, false);
        schedule.record(
            due,
            RefreshFacts {
                mine_ok: true,
                reviews_ok: true,
                shipment_scan_ok: false,
                mine_data_updated: false,
            },
            at(tick),
        );
    }

    let due = schedule.next(View::Mine, false, false);
    assert!(due.includes(View::Reviews), "{due:?}");
    schedule.record(
        due,
        RefreshFacts {
            mine_ok: true,
            reviews_ok: false,
            shipment_scan_ok: false,
            mine_data_updated: false,
        },
        at(3),
    );

    assert_eq!(
        schedule.age_note(View::Reviews, at(3)).as_deref(),
        Some("updated 10m ago")
    );
    let due = schedule.next(View::Mine, false, false);
    assert!(
        due.includes(View::Reviews),
        "retry after the failure: {due:?}"
    );
}

#[test]
fn partial_view_counts_as_fetched() {
    let start = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
    let at = |tick: i64| start + chrono::TimeDelta::minutes(5 * tick);
    let mut schedule = Schedule::default();
    let due = schedule.next(View::Mine, false, false);
    assert!(due.includes(View::Reviews), "{due:?}");
    schedule.record(
        due,
        RefreshFacts {
            mine_ok: true,
            reviews_ok: true,
            shipment_scan_ok: false,
            mine_data_updated: false,
        },
        at(1),
    );

    assert_eq!(schedule.age_note(View::Reviews, at(1)), None);
    let due = schedule.next(View::Mine, false, false);
    assert!(
        !due.includes(View::Reviews),
        "partial data is not retried: {due:?}"
    );
}

#[test]
fn shipment_scans_retry_until_an_attempt_succeeds() {
    let at = timefmt::parse_ts("2026-01-10T12:00:00Z").unwrap();
    let mut schedule = Schedule::default();

    let due = schedule.next(View::Mine, false, true);
    assert!(due.shipments());
    schedule.record(
        due,
        RefreshFacts {
            mine_ok: true,
            reviews_ok: true,
            shipment_scan_ok: false,
            mine_data_updated: false,
        },
        at,
    );

    let due = schedule.next(View::Mine, false, true);
    assert!(due.shipments(), "a skipped scan must stay due");
    schedule.record(
        due,
        RefreshFacts {
            mine_ok: true,
            reviews_ok: true,
            shipment_scan_ok: false,
            mine_data_updated: false,
        },
        at,
    );

    assert!(
        schedule.next(View::Mine, false, true).shipments(),
        "a failed scan must be retried"
    );
}
