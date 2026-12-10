use uncurses::buffer::TextBuffer;

use crate::changes::Changes;
use crate::cli::View;
use crate::{Sections, Ui, merged, paint_watch_frame, prs, queue, reviews, status};

pub(crate) fn watch_frame(sections: &Sections, ui: &Ui, width: u16, rows: u16) -> TextBuffer {
    let mut canvas = TextBuffer::new(width, rows);
    paint_watch_frame(
        &mut canvas,
        sections,
        ui,
        &Changes::default(),
        "",
        Some(("5m", false)),
        true,
    );
    canvas
}

/// A `Ui` for the given view with nothing selected and no filter.
pub(crate) fn ui(view: View) -> Ui {
    Ui {
        view,
        show_help: false,
        selected: None,
        scroll: None,
        search: String::new(),
        searching: false,
        branch: false,
    }
}

pub(crate) fn queue_row(n: i64, mine: bool, building: bool) -> queue::QueueRow {
    queue::QueueRow {
        position: n,
        number: n,
        author: if mine { "me" } else { "other" }.into(),
        title: format!("queue-{n}"),
        branch: String::new(),
        url: format!("https://queue/{n}"),
        mine,
        enqueued_at: None,
        build_started_at: None,
        checks: status::Checks {
            running: u64::from(building),
            ..status::Checks::default()
        },
        missing_required_checks: 0,
    }
}

pub(crate) fn queued_open_row(n: i64) -> prs::PrRow {
    prs::PrRow {
        number: n,
        is_draft: false,
        title: format!("open-queued-{n}"),
        branch: String::new(),
        approval: status::Approval::Approved,
        conflicts: false,
        status: None,
        checks: status::Checks::default(),
        unresolved: 0,
        unresolved_capped: false,
        queue: Some((n, "QUEUED".into())),
        url: format!("https://open/{n}"),
        updated_at: None,
        created_at: None,
    }
}

pub(crate) fn merged_row(n: i64) -> merged::MergedRow {
    merged::MergedRow {
        number: n,
        title: format!("merged-{n}"),
        branch: String::new(),
        url: format!("https://merged/{n}"),
        release: merged::ReleaseStatus::Unshipped,
        merged_at: None,
    }
}

pub(crate) fn review_row(n: i64) -> reviews::ReviewRow {
    reviews::ReviewRow {
        number: n,
        title: format!("review-{n:02}"),
        branch: String::new(),
        author: "other".into(),
        url: format!("https://review/{n}"),
        state: status::ReviewState::Awaiting,
        is_draft: false,
        updated_at: None,
    }
}
